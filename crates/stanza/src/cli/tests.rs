use std::cell::RefCell;
use std::ffi::OsString;
use std::io;
use std::rc::Rc;

use super::args::parse_arguments;
use super::look::Look;
use super::report::{FINDINGS_CHUNK, Report, empty_message, write_findings};
use super::run::finish_files;
use super::*;
use crate::engine::rules::Rule;
use crate::engine::types::{FileFindings, Finding, Located};
use crate::files::EmptyReason;
use crate::format::{Findings, Formatted, Unread};
use crate::pool::{SPAWNED, STACK_LADDER};
use crate::testing::docs::{PANIC, PATH, at_page_origin, output_fence};
use crate::testing::scratch::{Scratch, git};

#[derive(Clone, Default)]
pub(super) struct Captured(Rc<RefCell<Vec<u8>>>);

impl Captured {
    pub(super) fn take_text(&self) -> String {
        String::from_utf8(self.0.take()).unwrap()
    }
}

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn test_io() -> (Io, Captured, Captured) {
    let (stdout, stderr) = (Captured::default(), Captured::default());
    let cwd = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let io = Io {
        cwd: Ok(cwd.to_string_lossy().into_owned()),
        stack: Some(STACK_LADDER[0]),
        workers: None,
        look: Look::default(),
        stdin: stdin(""),
        stdout: Box::new(stdout.clone()),
        stderr: Box::new(stderr.clone()),
        unwritten: None,
    };

    (io, stdout, stderr)
}

pub(super) fn stdin(bytes: impl Into<Vec<u8>>) -> Box<dyn FnMut() -> io::Result<Vec<u8>>> {
    let bytes = bytes.into();
    Box::new(move || Ok(bytes.clone()))
}

fn argv(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

pub(super) fn run_cli(mut io: Io, args: &[&str]) -> i32 {
    execute(&command(&argv(args), None), &mut io)
}

fn ran(args: &[&str], setup: impl FnOnce(&mut Io)) -> (String, String, i32) {
    let (mut io, stdout, stderr) = test_io();
    setup(&mut io);
    let code = run_cli(io, args);
    (stdout.take_text(), stderr.take_text(), code)
}

fn run_at(dir: &str, args: &[&str], workers: &str) -> (String, String, i32) {
    ran(args, |io| {
        io.cwd = Ok(dir.to_owned());
        io.workers = Some(workers.to_owned());
    })
}

fn hook_in(dir: &str, event: impl Into<Vec<u8>>) -> (String, String, i32) {
    ran(&["hook"], |io| {
        io.cwd = Ok(dir.to_owned());
        io.stdin = stdin(event);
    })
}

fn writing(source: &str, stdout: Box<dyn Write>, stderr: Box<dyn Write>) -> Io {
    let (mut io, _, _) = test_io();
    io.stdin = stdin(source);
    io.stdout = stdout;
    io.stderr = stderr;
    io
}

fn spawning<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = SPAWNED.get();
    let done = work();
    (done, SPAWNED.get() - before)
}

fn run_with_workers(
    mode: &str,
    dir: &str,
    target: &str,
    workers: &str,
) -> (String, String, i32, usize) {
    let ((stdout, stderr, code), spawned) = spawning(|| run_at(dir, &[mode, target], workers));
    (stdout, stderr, code, spawned)
}

fn spawned_by(dir: &str, args: &[&str], source: &str) -> (String, i32, usize) {
    let ((_, stderr, code), spawned) = spawning(|| {
        ran(args, |io| {
            io.cwd = Ok(dir.to_owned());
            io.workers = Some("2".to_owned());
            io.stdin = stdin(source);
        })
    });

    (stderr, code, spawned)
}

#[test]
fn stanza_workers_reaches_the_pool_on_path_and_changed_runs_only() {
    const FILES: usize = 192;

    let scratch = Scratch::new("workers");
    let names: Vec<String> = (0..FILES).map(|index| format!("{index:04}.ts")).collect();
    for name in &names {
        scratch.write(name, "export {};\n");
    }

    let dir = scratch.path();
    let all = format!("{FILES} files");
    for (mode, outcome) in [("--check", "no findings"), ("--fix", "nothing to fix")] {
        for (target, files) in [("0000.ts", "1 file"), (".", all.as_str())] {
            let summary = format!("checked {files}, {outcome}\n");
            for (workers, spawned) in [("0", 0), ("2", 2)] {
                let (stdout, stderr, code, delta) = run_with_workers(mode, dir, target, workers);
                assert_eq!(
                    (stdout.as_str(), stderr.as_str(), code, delta),
                    ("", summary.as_str(), 0, spawned),
                    "{mode} {target} {workers}"
                );
            }
        }
    }

    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    for run in [&["--check", "."][..], &["--check", "--changed"]] {
        assert_eq!(
            spawned_by(dir, run, ""),
            (format!("checked {all}, no findings\n"), 0, 2),
            "{run:?}"
        );
    }

    assert_eq!(
        spawned_by(dir, &["--check", "--staged"], ""),
        (format!("checked {FILES} staged files, no findings\n"), 0, 0)
    );

    for name in &names {
        let stdin = spawned_by(dir, &["--check", "--stdin", name], "export {};\n");
        assert_eq!(stdin, (String::new(), 0, 0), "{name}");
    }
}

#[test]
fn a_stop_hook_formats_on_workers_and_matches_a_serial_stop() {
    const WALL: &str = include_str!("../../../../tests/fixtures/wall/wall.before.ts");

    let stop = |name: &str, workers: &str| {
        let tree = crash_tree(name, &[], true);
        let dir = tree.path();
        for index in 0..crate::pool::THRESHOLD * 8 {
            let source = if index % 7 == 0 { BRACED } else { WALL };
            tree.write(&format!("{index:04}.ts"), source);
        }

        let event = serde_json::json!({"hook_event_name": "Stop", "cwd": dir});
        let ((stdout, stderr, code), spawned) = spawning(|| {
            ran(&["hook"], |io| {
                io.cwd = Ok(dir.to_owned());
                io.workers = Some(workers.to_owned());
                io.stdin = stdin(event.to_string());
            })
        });

        let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, std::fs::read(entry.path()).unwrap())
            })
            .collect();

        files.sort();
        ((stdout, stderr, code, files), spawned)
    };

    let (serial, spawned) = stop("stop-serial", "0");
    assert_eq!(spawned, 0);
    assert_eq!((serial.1.as_str(), serial.2), ("", 0));
    assert!(
        serial.0.starts_with("{\"decision\":\"block\""),
        "{}",
        serial.0
    );
    assert_eq!(serial.3[0].1, UNBRACED.as_bytes());

    let (pooled, spawned) = stop("stop-pooled", "2");
    assert_eq!(spawned, 2);
    assert_eq!(pooled, serial);
}

#[test]
fn the_system_io_takes_stanza_workers_from_the_environment() {
    let workers = |name: &str| (name == "STANZA_WORKERS").then(|| OsString::from("64"));
    assert_eq!(
        Io::system(Ok("/".to_owned()), Some(STACK_LADDER[0]), workers)
            .workers
            .as_deref(),
        Some("64")
    );
    assert_eq!(
        Io::system(Ok("/".to_owned()), Some(STACK_LADDER[0]), |_| None).workers,
        None
    );
}

fn finished_with(pool_warning: Option<&str>) -> (String, String, i32) {
    let (mut io, stdout, stderr) = test_io();
    let args = parse_arguments(&["--check".into(), ".".into()]).unwrap();
    let generated = empty_message(EmptyReason::Generated, &[".".to_owned()]);
    let formatted = Formatted {
        findings: Findings::default(),
        failed: false,
        checked: 0,
        generated: 1,
        rewritten: Vec::new(),
        unread: Unread::default(),
        crashed: Vec::new(),
    };

    let code = finish_files(
        &args,
        &mut io,
        &formatted,
        &[],
        pool_warning.map(str::to_owned),
        Some(Box::new(move || vec![generated])),
    );
    (stdout.take_text(), stderr.take_text(), code)
}

pub(crate) fn printed(formatted: &Formatted, pool_warning: Option<String>) -> (String, String) {
    let (mut io, stdout, stderr) = test_io();
    let args = parse_arguments(&["--fix".into(), PATH.into()]).unwrap();
    finish_files(&args, &mut io, formatted, &[], pool_warning, None);
    (stdout.take_text(), stderr.take_text())
}

#[test]
fn a_worker_that_failed_to_start_is_one_warning_and_keeps_the_exit_code() {
    assert_eq!(
        finished_with(Some("1 of 3 worker threads failed to start")),
        (
            String::new(),
            "stanza: 1 of 3 worker threads failed to start\nstanza: nothing to format in ., generated files are skipped\n".to_owned(),
            0
        )
    );

    assert_eq!(
        finished_with(None),
        (
            String::new(),
            "stanza: nothing to format in ., generated files are skipped\n".to_owned(),
            0
        )
    );
}

#[test]
fn version_line_with_commit() {
    assert_eq!(
        version_line("1.2.3", Some("abc1234")),
        "stanza 1.2.3 (abc1234)\n"
    );
}

struct FillsUp {
    room: usize,
    written: Vec<u8>,
}

impl Write for FillsUp {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.room == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }

        let taken = bytes.len().min(self.room);
        self.room -= taken;
        self.written.extend_from_slice(&bytes[..taken]);
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn streamed_findings_match_the_whole_report_and_stop_at_the_first_failed_write() {
    let findings = Findings::new(vec![FileFindings {
        path: "a.ts".to_owned(),
        findings: (1..=4000)
            .map(|line| Finding {
                line,
                col: 1,
                rule: Rule::Wall,
                message: "x".repeat(40),
            })
            .collect(),
    }]);

    let located: Vec<Located> = findings.ordered().collect();
    let mut json = serde_json::to_vec(&located).unwrap();
    json.push(b'\n');
    let text: String = located
        .iter()
        .map(|located| {
            format!(
                "a.ts:{}:1: wall: {} (by hand)\n",
                located.finding.line,
                "x".repeat(40)
            )
        })
        .collect();

    for (json_flag, expected) in [(false, text.into_bytes()), (true, json)] {
        let mut whole = Vec::new();
        write_findings(&mut whole, &findings, Report::piped(json_flag)).unwrap();
        assert!(whole.len() > 2 * FINDINGS_CHUNK);
        assert_eq!(whole, expected);

        let mut out = FillsUp {
            room: FINDINGS_CHUNK * 3 / 2,
            written: Vec::new(),
        };

        let failed = write_findings(&mut out, &findings, Report::piped(json_flag)).unwrap_err();
        assert_eq!(failed.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(out.written, expected[..FINDINGS_CHUNK * 3 / 2]);
    }

    let closed = write_findings(&mut Closed, &findings, Report::Json).unwrap_err();
    assert_eq!(closed.kind(), io::ErrorKind::BrokenPipe);
}

struct Unflushed;

impl Write for Unflushed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }
}

#[test]
fn a_failed_flush_fails_only_a_running_hook_as_the_hook() {
    let tree = Scratch::new("unflushed");
    let flushed = |args: &[&str], agent_hooks: Option<&str>| {
        let mut io = writing("{}", Box::new(Unflushed), Box::new(Captured::default()));
        io.cwd = Ok(tree.path().to_owned());
        execute(&command(&argv(args), agent_hooks), &mut io)
    };

    assert_eq!(flushed(&["hook"], Some("0")), 2);
    assert_eq!(flushed(&["hook", "--bogus"], None), 2);
    assert_eq!(flushed(&["hook"], None), 1);
    assert_eq!(flushed(&["--version"], None), 2);
}

struct Full;

impl Write for Full {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failed_write_fails_the_run_and_a_closed_pipe_does_not() {
    let fix = ["--fix", "--stdin", "x.ts"];
    let stderr = Captured::default();
    let code = run_cli(
        writing(BRACED, Box::new(Full), Box::new(stderr.clone())),
        &fix,
    );
    let stderr = stderr.take_text();
    assert_eq!(code, 2);
    assert!(
        stderr.starts_with("stanza: cannot write output: "),
        "{stderr}"
    );

    let fix_json = ["--fix", "--json", "--stdin", "x.ts"];
    let sink = || Box::new(Captured::default());
    let written = |args: &[&str], stdout: Box<dyn Write>, stderr: Box<dyn Write>| {
        run_cli(writing(BRACED, stdout, stderr), args)
    };

    assert_eq!(written(&fix_json, sink(), Box::new(Full)), 2);

    let check = ["--check", "--stdin", "x.ts"];
    assert_eq!(written(&check, Box::new(Full), sink()), 2);
    assert_eq!(written(&fix, Box::new(Closed), sink()), 0);
    assert_eq!(written(&check, Box::new(Closed), sink()), 1);
    let check_json = ["--check", "--json", "--stdin", "x.ts"];
    assert_eq!(written(&check_json, Box::new(Closed), sink()), 1);

    let tree = crash_tree("unwritten", &[], true);
    let dir = tree.path();
    tree.write(".oxfmtrc.json", "{");
    let in_tree = |source: &str, stdout: Box<dyn Write>, stderr: Box<dyn Write>| {
        let mut io = writing(source, stdout, stderr);
        io.cwd = Ok(dir.to_owned());
        io
    };

    let warned = Captured::default();
    run_cli(in_tree(UNBRACED, sink(), Box::new(warned.clone())), &check);
    assert!(!warned.0.take().is_empty());
    for (source, expected) in [(UNBRACED, 0), (BRACED, 1)] {
        let stdout = Captured::default();
        let code = run_cli(
            in_tree(source, Box::new(stdout.clone()), Box::new(Full)),
            &check,
        );
        assert_eq!(code, expected);
        assert_eq!(stdout.0.take().is_empty(), expected == 0);
    }

    let write = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Write",
        "cwd": dir,
        "tool_input": {"file_path": tree.join("x.ts"), "content": BRACED},
    })
    .to_string();

    let hook = |stdout: Box<dyn Write>| {
        tree.write("x.ts", BRACED);
        run_cli(in_tree(&write, stdout, sink()), &["hook"])
    };

    assert_eq!(hook(Box::new(Full)), 1);
    assert_eq!(hook(Box::new(Closed)), 0);
}

#[test]
fn the_hook_prints_config_notices_as_the_hook_and_lost_output_as_stanza() {
    let tree = crash_tree("hook-notices", &[], true);
    let dir = tree.path();
    tree.write(".oxfmtrc.json", "{");
    let write = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Write",
        "cwd": dir,
        "tool_input": {"file_path": tree.join("x.ts"), "content": BRACED},
    })
    .to_string();

    let hook = |stdout: Box<dyn Write>| {
        tree.write("x.ts", BRACED);
        let stderr = Captured::default();
        let mut io = writing(&write, stdout, Box::new(stderr.clone()));
        io.cwd = Ok(dir.to_owned());
        let code = run_cli(io, &["hook"]);
        (code, stderr.take_text())
    };

    let notice =
        "stanza hook: cannot read the line width from .oxfmtrc.json, so the next source sets it\n";
    assert_eq!(hook(Box::new(Closed)), (0, notice.to_owned()));

    let (code, stderr) = hook(Box::new(Full));
    assert_eq!(code, 1);
    let lost = stderr.strip_prefix(notice).unwrap_or_default();
    assert!(
        lost.starts_with("stanza: cannot write output: "),
        "{stderr}"
    );

    tree.write("x.ts", BRACED);
    let edit = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Edit",
        "cwd": dir,
        "tool_input": {"file_path": tree.join("x.ts")},
    })
    .to_string();

    let (_, stderr, code) = hook_in(dir, edit);
    assert_eq!((stderr.as_str(), code), (notice, 0));
}

#[test]
fn agent_hooks_off_skips_flags_and_stdin() {
    let (mut io, stdout, stderr) = test_io();
    io.stdin = Box::new(|| Err(io::Error::from(io::ErrorKind::Other)));
    let hook_off = command(&argv(&["hook", "--bogus"]), Some("0"));
    assert_eq!(execute(&hook_off, &mut io), 0);
    assert!(stdout.0.take().is_empty() && stderr.0.take().is_empty());
}

const UNREADABLE: &str = "cannot read the working directory: no such file or directory";

#[test]
fn only_commands_that_parse_source_ask_for_a_stack() {
    let parses = |args: &[&str], agent_hooks: Option<&str>| {
        command(&argv(args), agent_hooks).parses_source()
    };

    for argv in [
        &["--version"][..],
        &["--help"],
        &["-h"],
        &[],
        &["--check"],
        &["--nope", "a.ts"],
    ] {
        assert!(!parses(argv, None), "{argv:?}");
    }

    for argv in [&["hook", "--bogus"][..], &["explain"], &["explain", "a.ts"]] {
        assert!(!parses(argv, None), "{argv:?}");
    }

    assert!(!parses(&["hook", "--bogus"], Some("0")));
    for argv in [
        &["hook"][..],
        &["explain", "a.ts:1"],
        &["--check", "a.ts"],
        &["--fix", "--stdin", "a.ts"],
    ] {
        assert!(parses(argv, None), "{argv:?}");
    }
}

#[test]
fn fix_stdin_echoes_the_input_on_every_failure_and_reports_it_in_the_array() {
    let entry = |path: &str, message: &str| {
        let entry = serde_json::json!([{
            "path": path, "line": 1, "col": 1, "rule": "error", "message": message, "fixable": false,
        }]);
        format!("{entry}\n")
    };

    let braced = |io: &mut Io| io.stdin = stdin(BRACED);
    let unreadable = |io: &mut Io| {
        io.cwd = Err(UNREADABLE.to_owned());
        io.stdin = stdin(BRACED);
    };
    let directory = |io: &mut Io| {
        io.stdin = Box::new(|| Err(io::Error::from_raw_os_error(libc::EISDIR)));
    };
    let stdin_error = "cannot read stdin: is a directory";
    let unsupported = "not a TypeScript or JavaScript file: notes.md";

    assert_eq!(
        ran(&["--fix", "--stdin", "a.ts"], unreadable),
        (BRACED.to_owned(), format!("stanza: {UNREADABLE}\n"), 2)
    );
    assert_eq!(
        ran(&["--fix", "--json", "--stdin", "a.ts"], unreadable),
        (BRACED.to_owned(), entry("a.ts", UNREADABLE), 2)
    );
    assert_eq!(
        ran(&["--fix", "--json", "--stdin", "notes.md"], braced),
        (BRACED.to_owned(), entry("notes.md", unsupported), 2)
    );
    assert_eq!(
        ran(&["--fix", "--stdin", "notes.md"], braced),
        (BRACED.to_owned(), format!("stanza: {unsupported}\n"), 2)
    );
    assert_eq!(
        ran(&["--fix", "--json", "--stdin", "a.ts"], directory),
        (String::new(), entry("a.ts", stdin_error), 2)
    );
    assert_eq!(
        ran(&["--fix", "--stdin", "a.ts"], directory),
        (String::new(), format!("stanza: {stdin_error}\n"), 2)
    );
    assert_eq!(
        ran(&["--check", "--json", "--stdin", "notes.md"], braced),
        ("[]\n".to_owned(), format!("stanza: {unsupported}\n"), 2)
    );
}

#[test]
fn a_panic_that_escapes_the_run_is_one_line() {
    let line = line!() + 1;
    let boom = || -> io::Result<Vec<u8>> { panic!("boom\n  twice") };
    let boom_at = format!("boom twice at {}:{line}", file!());
    let booming = |io: &mut Io| io.stdin = Box::new(boom);
    assert_eq!(
        ran(&["hook"], booming),
        (
            String::new(),
            format!("stanza hook: internal error: {boom_at}\n"),
            1
        )
    );
    assert_eq!(
        ran(&["--check", "--stdin", "/a.ts"], booming),
        (
            String::new(),
            format!("stanza: internal error: {boom_at}\n"),
            2
        )
    );
}

#[test]
fn fault_docs_internal_error_outside_a_file() {
    let line = line!() + 1;
    let index = || -> io::Result<Vec<u8>> { panic!("{PANIC}") };
    let (_, stderr, _) = ran(&["--check", "--stdin", PATH], |io| {
        io.stdin = Box::new(index)
    });
    assert_eq!(
        at_page_origin(&stderr, file!(), line),
        output_fence("Internal Error Outside a File")
    );
}

#[test]
fn fault_docs_unwritable_output() {
    let stderr = Captured::default();
    let generated = format!("// @generated\n{BRACED}");
    run_cli(
        writing(&generated, Box::new(Full), Box::new(stderr.clone())),
        &["--fix", "--stdin", PATH],
    );
    assert_eq!(stderr.take_text(), output_fence("Unwritable Output"));
}

const BRACED: &str = "if (a) {\n  b();\n}\nc();\n";

const UNBRACED: &str = "if (a) b();\nc();\n";

fn injected_at(file: &str, source: &str) -> String {
    let line = source
        .lines()
        .position(|line| line.ends_with(r#""injected panic");"#))
        .unwrap();

    format!("injected panic at crates/stanza/src/{file}:{}", line + 1)
}

fn injected() -> String {
    injected_at("format.rs", include_str!("../format.rs"))
}

fn config_injected() -> String {
    injected_at(
        "languages/javascript/config/module.rs",
        include_str!("../languages/javascript/config/module.rs"),
    )
}

fn crashed_line(path: &str, panic: &str) -> String {
    format!("{path}:1:1: error: internal error ({panic}), left untouched")
}

fn crash_line(path: &str, panic: &str) -> String {
    format!("internal error on {path}, left untouched: {panic}\n")
}

fn crashes() -> (String, String) {
    let panic = injected();
    (
        crashed_line("panics.ts", &panic),
        crash_line("panics.ts", &panic),
    )
}

fn crash_tree(name: &str, files: &[&str], repository: bool) -> Scratch {
    let tree = Scratch::new(&format!("crash-{name}"));
    for file in files {
        tree.write(file, BRACED);
    }

    if repository {
        git(tree.path(), &["init", "-q"]);
    }

    tree
}

fn read_in(dir: &str, file: &str) -> String {
    std::fs::read_to_string(format!("{dir}/{file}")).unwrap()
}

#[test]
fn git_writer_start_failure_names_check_attr_and_keeps_the_file() {
    let source = "if (a) {\n  b();\n}\n";
    let tree = crash_tree("writer", &[], true);
    let dir = tree.path();
    tree.write("a.ts", source);
    tree.write(".gitattributes", "*.ts linguist-generated=false\n");
    git(dir, &["add", "a.ts", ".gitattributes"]);

    let (stdout, stderr, code) = run_at(dir, &["--check", "a.ts"], "0");
    assert_eq!(
        (code, stdout.matches(": braces: ").count()),
        (1, 1),
        "{stdout}{stderr}"
    );

    crate::files::REFUSED_WRITER.set(Some(libc::EAGAIN));
    let (stdout, stderr, code) = run_at(dir, &["--check", "a.ts"], "0");
    crate::files::REFUSED_WRITER.set(None);

    assert_eq!(code, 2, "{stderr}");
    assert_eq!(
        stderr
            .lines()
            .filter(
                |line| *line == "stanza: git check-attr failed: resource temporarily unavailable"
            )
            .count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("internal error"), "{stderr}");
    assert!(!stdout.contains("a.ts"), "{stdout}");
    assert_eq!(read_in(dir, "a.ts"), source);
}

#[test]
fn a_panic_on_one_file_is_an_error_finding_and_the_other_files_still_run() {
    let (crashed, crash_line) = crashes();
    let tree = crash_tree("serial", &["a.ts", "panics.ts", "z.ts"], false);
    let dir = tree.path();
    let (stdout, stderr, code) = run_at(dir, &["--check", "."], "0");
    assert_eq!(
        (stderr.as_str(), code),
        (
            &*format!(
                "stanza: {crash_line}2 findings in 2 files, all fixable with --fix, 1 file failed\n"
            ),
            2
        )
    );
    assert!(
        stdout.lines().any(|line| line.starts_with("a.ts:")),
        "{stdout}"
    );
    assert!(
        stdout.lines().any(|line| line.starts_with("z.ts:")),
        "{stdout}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("panics.ts"))
            .collect::<Vec<_>>(),
        [&*crashed]
    );

    let (stdout, _, _) = run_at(dir, &["--check", "--json", "."], "0");
    let findings: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let entries: Vec<_> = findings
        .iter()
        .filter(|finding| finding["path"] == "panics.ts")
        .collect();

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["rule"], "error");

    let (stdout, stderr, code) = run_at(dir, &["--fix", "."], "0");
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            &*format!("{crashed}\n"),
            &*format!("stanza: {crash_line}rewrote 2 files, no findings left, 1 file failed\n"),
            2
        )
    );

    assert_eq!(read_in(dir, "a.ts"), UNBRACED);
    assert_eq!(read_in(dir, "z.ts"), UNBRACED);
    assert_eq!(read_in(dir, "panics.ts"), BRACED);
}

const PANICKING_CONFIG: &str =
    "import level from \"./panics.ts\";\nexport default [{ rules: { curly: level } }];\n";

fn config_crash_tree(name: &str, files: &[&str]) -> Scratch {
    let tree = crash_tree(name, &[], false);
    tree.write("broken/eslint.config.js", PANICKING_CONFIG);
    for file in std::iter::once(&"broken/panics.ts").chain(files) {
        tree.write(file, BRACED);
    }

    tree
}

#[test]
fn a_panic_evaluating_a_config_errors_only_the_files_that_need_it() {
    let targets = ["broken/a.ts", "broken/sub/b.ts", "fine/c.ts", "z.ts"];
    let panic = config_injected();
    for workers in ["4", "0"] {
        let tree = config_crash_tree(&format!("config-{workers}"), &targets);
        let dir = tree.path();
        let (stdout, stderr, code) = run_at(dir, &[&["--check"], &targets[..]].concat(), workers);
        assert_eq!(
            (stderr.as_str(), code),
            (
                &*format!(
                    "stanza: {}stanza: {}2 findings in 2 files, all fixable with --fix, 2 files failed\n",
                    crash_line("broken/a.ts", &panic),
                    crash_line("broken/sub/b.ts", &panic)
                ),
                2
            ),
            "{workers}"
        );

        for path in ["broken/a.ts", "broken/sub/b.ts"] {
            let lines: Vec<&str> = stdout
                .lines()
                .filter(|line| line.starts_with(path))
                .collect();
            assert_eq!(lines, [crashed_line(path, &panic)], "{workers}");
        }

        for path in ["fine/c.ts", "z.ts"] {
            assert!(
                stdout
                    .lines()
                    .any(|line| line.starts_with(&format!("{path}:"))
                        && !line.contains("internal error")),
                "{workers} {stdout}"
            );
        }

        let (_, _, code) = run_at(dir, &[&["--fix"], &targets[..]].concat(), workers);
        assert_eq!(code, 2);
        assert_eq!(read_in(dir, "broken/a.ts"), BRACED);
        assert_eq!(read_in(dir, "broken/sub/b.ts"), BRACED);
        assert_eq!(read_in(dir, "fine/c.ts"), UNBRACED);
        assert_eq!(read_in(dir, "z.ts"), UNBRACED);
    }
}

#[test]
fn config_panic_first_location() {
    let tree = config_crash_tree("first-location", &["broken/a.ts", "broken/b.ts"]);
    let dir = tree.path();
    let (_, stderr, code) = run_at(dir, &["--check", "broken/a.ts", "broken/b.ts"], "0");
    let lines: Vec<String> = stderr
        .lines()
        .take(2)
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(
        (lines, code),
        (
            vec![
                format!("stanza: {}", crash_line("broken/a.ts", &config_injected())),
                format!(
                    "stanza: {}",
                    crash_line(
                        "broken/b.ts",
                        "injected panic at crates/stanza/src/memo.rs:16"
                    )
                ),
            ],
            2
        )
    );
    assert_eq!(stderr.matches(" at crates/").count(), 2, "{stderr}");
}

#[test]
fn a_config_no_file_needs_is_never_evaluated() {
    let targets = ["broken/a.ts", "z.ts"];
    let tree = config_crash_tree("unneeded", &targets);
    let dir = tree.path();
    let (stdout, stderr, code) = run_at(
        dir,
        &[&["--check", "--no-braces"], &targets[..]].concat(),
        "4",
    );

    assert_eq!(
        (stderr.as_str(), code),
        ("2 findings in 2 files, all fixable with --fix\n", 1),
        "{stdout}"
    );
    assert!(!stdout.contains("internal error"), "{stdout}");
    assert_eq!(
        crate::languages::javascript::config::module::parses(&format!(
            "{dir}/broken/eslint.config.js"
        )),
        0
    );
}

#[test]
fn a_panic_evaluating_a_width_config_errors_the_files_it_sizes() {
    let panic = config_injected();
    for workers in ["4", "0"] {
        let tree = config_crash_tree(&format!("width-{workers}"), &["wide/d.ts", "z.ts"]);
        let dir = tree.path();
        tree.write(
            "wide/prettier.config.js",
            "import width from \"../broken/panics.ts\";\nexport default { printWidth: width };\n",
        );

        let (stdout, stderr, _) = run_at(
            dir,
            &["--check", "--no-braces", "wide/d.ts", "z.ts"],
            workers,
        );
        assert_eq!(
            stderr,
            format!(
                "stanza: {}1 finding in 1 file, fixable with --fix, 1 file failed\n",
                crash_line("wide/d.ts", &panic)
            ),
            "{workers}"
        );
        let crashed: Vec<&str> = stdout
            .lines()
            .filter(|line| line.contains("internal error"))
            .collect();
        assert_eq!(crashed, [crashed_line("wide/d.ts", &panic)], "{workers}");
    }
}

fn overridden_tree(name: &str, targets: &[String]) -> Scratch {
    let tree = crash_tree(name, &[], false);
    tree.write(
        "eslint.config.js",
        "export default [{ rules: { curly: \"error\" } }, { files: [\"off/**\"], rules: { curly: \"off\" } }];\n",
    );

    tree.write(
        ".prettierrc.json",
        r#"{ "printWidth": 100, "overrides": [{ "files": "*.narrow.ts", "options": { "printWidth": 40 } }] }"#,
    );

    for target in targets {
        tree.write(
            target,
            "if (condition) {\n  doSomethingWithAVeryLongName(argumentOne, argumentTwo);\n}\nnext();\n",
        );
    }

    tree
}

#[test]
fn workers_sharing_valid_configs_resolve_each_file_as_a_serial_run_does() {
    let targets: Vec<String> = (0..300)
        .map(|index| {
            let dir = if index % 2 == 0 { "" } else { "off/" };
            let name = if index % 3 == 0 { "narrow.ts" } else { "ts" };
            format!("{dir}{index:03}.{name}")
        })
        .collect();

    let checked = |dir: &str, workers: &str| {
        let args: Vec<&str> = std::iter::once("--check")
            .chain(targets.iter().map(String::as_str))
            .collect();
        run_at(dir, &args, workers).0
    };

    let pooled_tree = overridden_tree("valid-pooled", &targets);
    let serial_tree = overridden_tree("valid-serial", &targets);
    let pooled = checked(pooled_tree.path(), "4");
    assert_eq!(pooled, checked(serial_tree.path(), "0"));

    let rules = |path: &str| -> Vec<&str> {
        pooled
            .lines()
            .filter(|line| line.starts_with(&format!("{path}:")))
            .filter_map(|line| line.split(": ").nth(1))
            .collect()
    };

    assert_eq!(rules("000.narrow.ts"), ["after-multiline"]);
    assert_eq!(rules("002.ts"), ["after-multiline"]);
    assert_eq!(rules("off/003.narrow.ts"), ["braces", "after-multiline"]);
    assert_eq!(rules("off/001.ts"), ["braces"]);
    for config in ["eslint.config.js", ".prettierrc.json"] {
        assert_eq!(
            crate::languages::javascript::config::module::parses(&format!(
                "{}/{config}",
                pooled_tree.path()
            )),
            1,
            "{config}"
        );
    }
}

#[test]
fn every_worker_replays_a_config_panic_and_parses_the_config_once() {
    let targets: Vec<String> = (0..300)
        .map(|index| match index % 2 {
            0 => format!("broken/s{}/{index:03}.ts", index % 10),
            _ => format!("fine/{index:03}.ts"),
        })
        .collect();

    let files: Vec<&str> = targets.iter().map(String::as_str).collect();
    let tree = config_crash_tree("config-pool", &files);
    let dir = tree.path();
    let args: Vec<&str> = std::iter::once("--check")
        .chain(files.iter().copied())
        .collect();
    let (stdout, stderr, code) = run_at(dir, &args, "4");
    assert_eq!(code, 2);
    assert_eq!(stderr.lines().count(), 151, "{stderr}");
    assert_eq!(
        stderr.lines().last(),
        Some("150 findings in 150 files, all fixable with --fix, 150 files failed")
    );
    for path in &targets {
        let crashed = stdout
            .lines()
            .any(|line| line.starts_with(&format!("{path}:")) && line.contains("injected panic"));
        assert_eq!(crashed, path.starts_with("broken"), "{path}");
    }

    assert_eq!(
        crate::languages::javascript::config::module::parses(&format!(
            "{dir}/broken/eslint.config.js"
        )),
        1
    );
}

#[test]
fn a_pooled_run_reports_a_panic_as_the_serial_run_does() {
    let crash_line = crash_line("0149-panics.ts", &injected());
    let names: Vec<String> = (0..300)
        .map(|index| match index {
            149 => "0149-panics.ts".to_owned(),
            _ => format!("{index:04}.ts"),
        })
        .collect();

    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let trees = ["unpooled", "pooled"].map(|name| crash_tree(name, &names, false));
    for (mode, summary) in [
        (
            "--check",
            "299 findings in 299 files, all fixable with --fix, 1 file failed",
        ),
        (
            "--fix",
            "rewrote 299 files, no findings left, 1 file failed",
        ),
    ] {
        let serial = run_with_workers(mode, trees[0].path(), ".", "0");
        let pooled = run_with_workers(mode, trees[1].path(), ".", "2");
        assert_eq!(pooled, (serial.0.clone(), serial.1.clone(), 2, 2), "{mode}");
        assert_eq!(serial.1, format!("stanza: {crash_line}{summary}\n"));
    }

    for tree in &trees {
        assert_eq!(read_in(tree.path(), "0149-panics.ts"), BRACED);
        assert_eq!(read_in(tree.path(), "0148.ts"), UNBRACED);
        assert_eq!(read_in(tree.path(), "0150.ts"), UNBRACED);
    }
}

#[test]
fn changed_and_staged_runs_report_a_panic_and_go_on() {
    let (crashed, crash_line) = crashes();
    let tree = crash_tree("changed", &["a.ts", "panics.ts", "z.ts"], true);
    let dir = tree.path();
    let (stdout, stderr, code) = run_at(dir, &["--fix", "--changed"], "0");
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            &*format!("{crashed}\n"),
            &*format!("stanza: {crash_line}rewrote 2 files, no findings left, 1 file failed\n"),
            2
        )
    );

    assert_eq!(read_in(dir, "a.ts"), UNBRACED);
    assert_eq!(read_in(dir, "panics.ts"), BRACED);

    for file in ["a.ts", "z.ts"] {
        tree.write(file, BRACED);
    }

    git(dir, &["add", "."]);
    let (stdout, stderr, code) = run_at(dir, &["--check", "--staged"], "0");
    assert_eq!(code, 2);
    assert!(
        stderr.starts_with(&format!("stanza: {crash_line}")),
        "{stderr}"
    );
    for file in ["a.ts:", "z.ts:", &crashed] {
        assert!(
            stdout.lines().any(|line| line.starts_with(file)),
            "{stdout}"
        );
    }
}

#[test]
fn fix_stdin_passes_a_file_it_panics_on_through() {
    let (crashed, crash_line) = crashes();
    let braced = |io: &mut Io| io.stdin = stdin(BRACED);
    let (stdout, stderr, code) = ran(&["--fix", "--stdin", "panics.ts"], braced);
    assert_eq!(stdout, BRACED);
    assert_eq!(
        (stderr.as_str(), code),
        (&*format!("{crashed}\nstanza: {crash_line}"), 2)
    );

    let (stdout, stderr, code) = ran(&["--fix", "--json", "--stdin", "panics.ts"], braced);
    let findings: Vec<serde_json::Value> = serde_json::from_str(&stderr).unwrap();
    assert_eq!((stdout.as_str(), code), (BRACED, 2));
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["rule"], "error");
    assert_eq!(
        findings[0]["message"],
        format!("internal error ({}), left untouched", injected())
    );
}

#[test]
fn every_hook_event_reports_a_panic_and_exits_1() {
    let (_, crash_line) = crashes();
    let tree = crash_tree("hook", &["a.ts", "panics.ts", "z.ts"], true);
    let dir = tree.path();
    let stop = format!(r#"{{"hook_event_name":"Stop","cwd":"{dir}"}}"#);
    let (stdout, stderr, code) = hook_in(dir, stop);
    assert_eq!(
        (stderr.as_str(), code),
        (&*format!("stanza hook: {crash_line}"), 1)
    );
    let reason: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        reason["reason"].as_str().unwrap().contains(&format!(
            "\npanics.ts\n  line 1: internal error ({}), left untouched (error)\n",
            injected()
        )),
        "{stdout}"
    );

    assert_eq!(read_in(dir, "a.ts"), UNBRACED);
    assert_eq!(read_in(dir, "z.ts"), UNBRACED);
    assert_eq!(read_in(dir, "panics.ts"), BRACED);

    let edit = format!(
        r#"{{"hook_event_name":"PostToolUse","tool_name":"Edit","cwd":"{dir}","tool_input":{{"file_path":"{dir}/panics.ts"}}}}"#
    );
    let write = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Write",
        "cwd": dir,
        "tool_input": {"file_path": format!("{dir}/panics.ts"), "content": BRACED},
    });

    for event in [edit, write.to_string()] {
        assert_eq!(
            hook_in(dir, event),
            (String::new(), format!("stanza hook: {crash_line}"), 1)
        );
    }

    assert_eq!(read_in(dir, "panics.ts"), BRACED);
}
