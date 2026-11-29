use std::any::Any;
use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::engine::rules::Rule;
use crate::engine::types::{Braces, FileFindings, Finding, Fixed, Located, Mode, compare_in_file};
use crate::files::{Changed, is_generated_header};
use crate::os::{access, reason};
use crate::signals;
use crate::step::{Decoded, Unread, decode, format_text};

const CHANGED: &str = "changed while stanza ran, left untouched";

pub fn read_text(path: &str) -> Decoded {
    match fs::read(path) {
        Ok(bytes) => decode(bytes),
        Err(error) => Err(format!("cannot read: {}", reason(&error))),
    }
}

pub struct Input {
    pub path: String,
    pub output: String,
    pub text: Decoded,
    pub lines: Option<Changed>,
}

pub struct Run {
    pub mode: Mode,
    pub braces: Option<Braces>,
    pub write: bool,
}

#[derive(Default)]
pub struct Findings {
    files: Vec<FileFindings>,
}

impl Findings {
    pub fn new(mut files: Vec<FileFindings>) -> Self {
        files.retain(|file| !file.findings.is_empty());
        for file in &mut files {
            file.findings.sort_by(compare_in_file);
        }

        files.sort_by(|left, right| left.path.cmp(&right.path));
        Findings { files }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn files(&self) -> &[FileFindings] {
        &self.files
    }

    pub fn ordered(&self) -> impl Iterator<Item = Located<'_>> {
        self.files.iter().flat_map(FileFindings::located)
    }
}

#[derive(Default)]
pub struct Formatted {
    pub findings: Findings,
    pub failed: bool,
    pub checked: usize,
    pub generated: usize,
    pub rewritten: Vec<String>,
    pub unread: Unread,
    pub crashed: Vec<String>,
}

impl Formatted {
    pub fn only_generated(&self) -> bool {
        self.checked == 0 && self.generated > 0
    }
}

#[derive(Default)]
pub struct Outcome {
    pub findings: FileFindings,
    pub failed: bool,
    pub generated: bool,
    pub kept: Option<String>,
    pub rewritten: Option<String>,
    pub unread: Unread,
    pub crashed: Option<String>,
}

impl Outcome {
    pub(crate) fn failure(path: String, rule: Rule, message: String, unread: Unread) -> Self {
        let finding = Finding {
            line: 1,
            col: 1,
            rule,
            message,
        };

        Outcome {
            findings: FileFindings {
                path,
                findings: vec![finding],
            },
            failed: true,
            unread,
            ..Outcome::default()
        }
    }
}

fn temp_path(real: &Path) -> PathBuf {
    let random = RandomState::new().build_hasher().finish();
    let name = format!(".stanza-{}-{random:016x}.tmp", std::process::id());
    real.parent().unwrap_or(Path::new("/")).join(name)
}

#[cfg(debug_assertions)]
fn pause_at(point: &str) {
    if std::env::var_os("STANZA_PAUSE").is_some_and(|value| value == point) {
        eprintln!("stanza: paused at {point}");
        let _ = io::Read::read_to_end(&mut io::stdin(), &mut Vec::new());
    }
}

#[cfg(not(debug_assertions))]
fn pause_at(_: &str) {}

fn create_temp(temp: &Path, text: &str) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp)?;

    file.write_all(text.as_bytes())?;
    Ok(file)
}

enum Written {
    Fixed,
    Changed,
    Truncated(io::Error),
}

fn unchanged(real: &Path, read: &str) -> io::Result<bool> {
    Ok(fs::read(real)? == read.as_bytes())
}

#[cfg(target_os = "macos")]
fn copy_attributes(from: &File, to: &File) -> bool {
    let flags = libc::COPYFILE_ACL | libc::COPYFILE_XATTR;
    unsafe {
        libc::fcopyfile(
            from.as_raw_fd(),
            to.as_raw_fd(),
            std::ptr::null_mut(),
            flags,
        ) == 0
    }
}

#[cfg(target_os = "linux")]
fn attribute_names(from: &File) -> Option<Vec<u8>> {
    loop {
        let size = unsafe { libc::flistxattr(from.as_raw_fd(), std::ptr::null_mut(), 0) };
        if size == 0 {
            return Some(Vec::new());
        }

        if size < 0 {
            let error = io::Error::last_os_error();
            return (error.raw_os_error() == Some(libc::ENOTSUP)).then(Vec::new);
        }

        let mut names = vec![0u8; size.cast_unsigned()];
        let listed =
            unsafe { libc::flistxattr(from.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };

        if let Ok(listed) = usize::try_from(listed) {
            names.truncate(listed);
            return Some(names);
        }

        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) {
            return None;
        }
    }
}

#[cfg(target_os = "linux")]
fn copy_attribute(from: &File, to: &File, name: &std::ffi::CStr) -> bool {
    let size = unsafe { libc::fgetxattr(from.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
    let Ok(size) = usize::try_from(size) else {
        return false;
    };

    let mut value = vec![0u8; size];
    let read = unsafe {
        libc::fgetxattr(
            from.as_raw_fd(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };

    let Some(read) = usize::try_from(read)
        .ok()
        .filter(|read| *read <= value.len())
    else {
        return false;
    };

    unsafe {
        libc::fsetxattr(
            to.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            read,
            0,
        ) == 0
    }
}

#[cfg(target_os = "linux")]
fn split_names(names: &[u8]) -> impl Iterator<Item = &std::ffi::CStr> {
    names
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|name| std::ffi::CStr::from_bytes_with_nul(name).ok())
}

#[cfg(target_os = "linux")]
fn copy_attributes(from: &File, to: &File) -> bool {
    let (Some(kept), Some(inherited)) = (attribute_names(from), attribute_names(to)) else {
        return false;
    };

    let removed = split_names(&inherited)
        .filter(|name| !split_names(&kept).any(|kept| kept == *name))
        .all(|name| unsafe { libc::fremovexattr(to.as_raw_fd(), name.as_ptr()) == 0 });

    removed && split_names(&kept).all(|name| copy_attribute(from, to, name))
}

fn adopt_temp(
    file: &File,
    temp: &Path,
    real: &Path,
    target: &Metadata,
    read: &str,
) -> io::Result<Option<Written>> {
    let created = file.metadata()?;
    if created.uid() != target.uid() || created.gid() != target.gid() {
        match fchown(file, Some(target.uid()), Some(target.gid())) {
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => return Ok(None),
            owned => owned?,
        }
    }

    if !copy_attributes(&File::open(real)?, file) {
        return Ok(None);
    }

    file.set_permissions(fs::Permissions::from_mode(target.mode() & 0o7777))?;
    if !unchanged(real, read)? {
        return Ok(Some(Written::Changed));
    }

    match fs::rename(temp, real) {
        Ok(()) => Ok(Some(Written::Fixed)),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EBUSY | libc::EXDEV | libc::EPERM | libc::ENOTSUP)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn replace_file(
    real: &Path,
    text: &str,
    target: &Metadata,
    read: &str,
) -> io::Result<Option<Written>> {
    let temp = temp_path(real);
    let file = match create_temp(&temp, text) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(&temp);
            return match error.raw_os_error() {
                Some(libc::EACCES | libc::EPERM) => Ok(None),
                _ => Err(error),
            };
        }
    };

    pause_at("temp");
    let adopted = adopt_temp(&file, &temp, real, target, read);
    if !matches!(adopted, Ok(Some(Written::Fixed))) {
        let _ = fs::remove_file(&temp);
    }

    adopted
}

fn write_in_place(real: &Path, text: &str, read: &str) -> io::Result<Written> {
    let original = fs::read(real)?;
    if original != read.as_bytes() {
        return Ok(Written::Changed);
    }

    let mut file = File::create(real)?;
    pause_at("in-place");
    let written = file.write_all(text.as_bytes());

    // The restore opens the file again, which a full descriptor table refuses while this one is open.
    drop(file);

    match written {
        Ok(()) => Ok(Written::Fixed),
        Err(error) if fs::write(real, original).is_err() => Ok(Written::Truncated(error)),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "macos")]
fn renamable(real: &Path) -> bool {
    const DELETE_OK: libc::c_int = 1 << 12;
    access(real, DELETE_OK).is_ok()
}

#[cfg(target_os = "linux")]
fn renamable(_: &Path) -> bool {
    true
}

fn write_file(path: &str, text: &str, read: &str) -> io::Result<Written> {
    let _writing = signals::writing();
    let real = fs::canonicalize(path)?;
    let target = fs::metadata(&real)?;
    access(&real, libc::W_OK)?;

    if target.nlink() == 1
        && renamable(&real)
        && let Some(written) = replace_file(&real, text, &target, read)?
    {
        return Ok(written);
    }

    write_in_place(&real, text, read)
}

fn unwritten(written: io::Result<Written>) -> Option<Finding> {
    let message = match written {
        Ok(Written::Fixed) => return None,
        Ok(Written::Changed) => CHANGED.to_owned(),
        Ok(Written::Truncated(error)) => format!(
            "cannot write: {}, restore failed, the file may be truncated",
            reason(&error)
        ),
        Err(error) => format!("cannot write: {}", reason(&error)),
    };

    Some(Finding {
        line: 1,
        col: 1,
        rule: Rule::Write,
        message,
    })
}

#[derive(Default)]
enum Catch {
    #[default]
    Off,
    On {
        origin: Option<String>,
    },
}

thread_local! {
    static CATCH: Cell<Catch> = const { Cell::new(Catch::Off) };
}

pub fn silence_caught_panics() {
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| match CATCH.try_with(Cell::take) {
        Ok(Catch::Off) | Err(_) => report(info),
        Ok(Catch::On { origin }) => {
            // First wins: config evaluation catches a panic and raises its text again from memo.rs.
            let origin = origin.or_else(|| {
                info.location()
                    .map(|at| format!("{}:{}", at.file(), at.line()))
            });
            CATCH.set(Catch::On { origin });
        }
    }));
}

pub fn panic_text(payload: &(dyn Any + Send)) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");

    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn catch_panic<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    static SILENCED: Once = Once::new();
    SILENCED.call_once(silence_caught_panics);

    let outer = CATCH.replace(Catch::On { origin: None });
    let caught = panic::catch_unwind(AssertUnwindSafe(work));
    let inner = CATCH.replace(outer);
    caught.map_err(|payload| match inner {
        Catch::On {
            origin: Some(origin),
        } => format!("{} at {origin}", panic_text(&*payload)),
        _ => panic_text(&*payload),
    })
}

#[cfg(test)]
pub const PANICS: &str = "panics.ts";

fn crashed(output: String, panic: &str, unread: Unread) -> Outcome {
    let line = format!("internal error on {output}, left untouched: {panic}");
    let message = format!("internal error ({panic}), left untouched");
    Outcome {
        crashed: Some(line),
        ..Outcome::failure(output, Rule::Error, message, unread)
    }
}

pub fn format_file(input: Input, run: &Run) -> Outcome {
    let Input {
        path,
        output,
        text,
        lines,
    } = input;

    let mut unread = Unread::default();
    let caught = catch_panic(|| {
        #[cfg(test)]
        assert!(!path.ends_with(PANICS), "injected panic");
        text.as_deref().map(|text| {
            (!is_generated_header(text))
                .then(|| format_text(&path, text, run.mode, run.braces, &mut unread, lines))
        })
    });

    let result = match caught {
        Err(panic) => return crashed(output, &panic, unread),
        Ok(Err(message)) => {
            return Outcome::failure(output, Rule::Parse, message.clone(), unread);
        }
        Ok(Ok(None)) => {
            return Outcome {
                generated: true,
                unread,
                ..Outcome::default()
            };
        }
        Ok(Ok(Some(result))) => result,
    };

    let fixed = match result.fixed {
        Some(Fixed {
            error: Some(error), ..
        }) => {
            let message = format!("fixed text does not parse ({error}), left untouched");
            return Outcome::failure(output, Rule::Error, message, unread);
        }
        Some(Fixed { text, error: None }) => Some(text),
        None => None,
    };

    let mut findings = result.findings;
    let mut failed = result.parse_error;
    let mut kept = None;
    let mut rewritten = None;
    if let (Some(fixed), Ok(read)) = (fixed, &text) {
        if !run.write {
            kept = Some(fixed);
        } else if let Some(unwritten) = unwritten(write_file(&path, &fixed, read)) {
            findings.push(unwritten);
            failed = true;
        } else {
            rewritten = Some(output.clone());
        }
    }

    Outcome {
        findings: FileFindings {
            path: output,
            findings,
        },
        failed,
        kept,
        rewritten,
        unread,
        ..Outcome::default()
    }
}

pub fn merge_outcomes(outcomes: Vec<Outcome>) -> Formatted {
    let mut files = Vec::new();
    let mut merged = Formatted::default();
    for outcome in outcomes {
        files.push(outcome.findings);
        merged.failed |= outcome.failed;
        merged.checked += usize::from(!outcome.generated);
        merged.generated += usize::from(outcome.generated);
        merged.rewritten.extend(outcome.rewritten);
        merged.unread.braces.extend(outcome.unread.braces);
        merged.unread.width.extend(outcome.unread.width);
        merged.crashed.extend(outcome.crashed);
    }

    Formatted {
        findings: Findings::new(files),
        ..merged
    }
}

pub fn format_inputs(inputs: impl Iterator<Item = Input>, run: &Run) -> Formatted {
    merge_outcomes(inputs.map(|input| format_file(input, run)).collect())
}

pub fn hard_linked(path: &str, run: &Run) -> bool {
    run.mode == Mode::Fix && run.write && fs::metadata(path).is_ok_and(|meta| meta.nlink() > 1)
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use crate::cli::printed;
    use crate::testing::docs::{PANIC, PATH, at_page_origin, before_summary, output_fence};
    use crate::testing::scratch::Scratch;

    const SPREAD: &str = "function f() {\n  const x = {\n    a,\n  };\n  log(x);\n}\n";

    const SPACED: &str = "function f() {\n  const x = {\n    a,\n  };\n\n  log(x);\n}\n";

    fn fix(file: &Path) -> Formatted {
        fix_after(file, |_| {})
    }

    fn fix_after(file: &Path, between: impl FnOnce(&Path)) -> Formatted {
        let path = file.to_string_lossy().into_owned();
        let input = Input {
            output: "a.ts".to_owned(),
            text: read_text(&path),
            path,
            lines: None,
        };

        between(file);
        let run = Run {
            mode: Mode::Fix,
            braces: Some(Braces::Off),
            write: true,
        };

        format_inputs([input].into_iter(), &run)
    }

    #[test]
    fn a_panic_names_the_file_it_left_untouched() {
        let outcome = crashed("a.ts".to_owned(), "boom", Unread::default());
        assert_eq!(
            outcome.crashed.as_deref(),
            Some("internal error on a.ts, left untouched: boom")
        );
    }

    fn unwritten_rows(written: Written) -> String {
        let outcome = Outcome {
            findings: FileFindings {
                path: PATH.to_owned(),
                findings: unwritten(Ok(written)).into_iter().collect(),
            },
            failed: true,
            ..Outcome::default()
        };

        printed(&merge_outcomes(vec![outcome]), None).0
    }

    fn crash_printed() -> (String, String) {
        let line = line!() + 1;
        let panic = catch_panic(|| panic!("{PANIC}")).unwrap_err();
        let panic = at_page_origin(&panic, file!(), line);
        let outcome = crashed(PATH.to_owned(), &panic, Unread::default());
        printed(&merge_outcomes(vec![outcome]), None)
    }

    #[test]
    fn fault_docs_changed_file() {
        assert_eq!(
            unwritten_rows(Written::Changed),
            output_fence("Changed File")
        );
    }

    #[test]
    fn fault_docs_possibly_truncated_file() {
        let full = io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(
            unwritten_rows(Written::Truncated(full)),
            output_fence("Possibly Truncated File")
        );
    }

    #[test]
    fn fault_docs_internal_error() {
        assert_eq!(crash_printed().0, output_fence("Internal Error"));
    }

    #[test]
    fn fault_docs_internal_error_on_stderr() {
        assert_eq!(
            before_summary(&crash_printed().1),
            output_fence("Internal Error on Stderr")
        );
    }

    #[test]
    fn a_failed_file_beside_a_generated_one_counts_as_checked() {
        let generated = Outcome {
            generated: true,
            ..Outcome::default()
        };

        let failed = Outcome::failure(
            "a.ts".to_owned(),
            Rule::Parse,
            "x".to_owned(),
            Unread::default(),
        );
        let merged = merge_outcomes(vec![generated, failed]);
        assert_eq!((merged.checked, merged.generated), (1, 1));
        assert!(!merged.only_generated());

        let generated = || Outcome {
            generated: true,
            ..Outcome::default()
        };

        assert!(merge_outcomes(vec![generated(), generated()]).only_generated());
        assert!(!merge_outcomes(Vec::new()).only_generated());
    }

    #[test]
    fn merged_findings_sort_by_path_then_position() {
        let finding = |line, col, rule| Finding {
            line,
            col,
            rule,
            message: String::new(),
        };

        let outcome = |path: &str, findings| Outcome {
            findings: FileFindings {
                path: path.to_owned(),
                findings,
            },
            ..Outcome::default()
        };

        let merged = merge_outcomes(vec![
            outcome(
                "z.ts",
                vec![
                    finding(3, 1, Rule::Wall),
                    finding(1, 5, Rule::Wall),
                    finding(1, 2, Rule::Wall),
                ],
            ),
            outcome("m.ts", Vec::new()),
            outcome(
                "a.ts",
                vec![
                    finding(2, 1, Rule::Wall),
                    finding(1, 9, Rule::Wall),
                    finding(2, 1, Rule::BlockSpacing),
                ],
            ),
        ]);

        let paths: Vec<&str> = merged
            .findings
            .files()
            .iter()
            .map(|file| file.path.as_str())
            .collect();

        assert_eq!(paths, ["a.ts", "z.ts"]);

        let order: Vec<(&str, usize, usize, Rule)> = merged
            .findings
            .ordered()
            .map(|at| (at.path, at.finding.line, at.finding.col, at.finding.rule))
            .collect();

        assert_eq!(
            order,
            [
                ("a.ts", 1, 9, Rule::Wall),
                ("a.ts", 2, 1, Rule::BlockSpacing),
                ("a.ts", 2, 1, Rule::Wall),
                ("z.ts", 1, 2, Rule::Wall),
                ("z.ts", 1, 5, Rule::Wall),
                ("z.ts", 3, 1, Rule::Wall),
            ]
        );
    }

    #[test]
    fn invalid_utf8_is_a_parse_finding() {
        let input = Input {
            path: "a.ts".to_owned(),
            output: "a.ts".to_owned(),
            text: decode(vec![b'a', 0xe9]),
            lines: None,
        };

        let run = Run {
            mode: Mode::Fix,
            braces: Some(Braces::Off),
            write: false,
        };

        let outcome = format_file(input, &run);
        assert!(outcome.failed);
        let findings: Vec<(Rule, &str)> = outcome
            .findings
            .located()
            .map(|located| (located.finding.rule, located.finding.message.as_str()))
            .collect();

        assert_eq!(findings, [(Rule::Parse, "not valid UTF-8, left untouched")]);
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();

        names.sort();
        names
    }

    #[test]
    fn a_caught_panic_prints_no_report_and_reads_as_one_line() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "format::tests::a_caught_panic_in_its_own_process",
                "--ignored",
                "--nocapture",
            ])
            .env("RUST_BACKTRACE", "1")
            .output()
            .unwrap();

        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{stderr}");
        assert!(
            String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{stderr}"
        );
        assert!(!stderr.contains("panicked"), "{stderr}");
    }

    #[test]
    #[ignore = "a_caught_panic_prints_no_report_and_reads_as_one_line runs it alone in a child process"]
    fn a_caught_panic_in_its_own_process() {
        let line = line!() + 1;
        let caught: Result<(), String> = catch_panic(|| panic!("caught\n  on two lines"));
        assert_eq!(caught, at("caught on two lines", line));
    }

    fn at(text: &str, line: u32) -> Result<(), String> {
        Err(format!("{text} at {}:{line}", file!()))
    }

    #[test]
    fn caught_panic_source_locations_name_the_line_that_panicked() {
        let line = line!() + 1;
        let caught: Result<(), String> = catch_panic(|| panic!("boom\n  twice"));
        assert_eq!(caught, at("boom twice", line));
    }

    #[test]
    fn caught_panic_source_locations_nest() {
        let mut inner = Ok(());
        let mut line = 0;
        let outer: Result<(), String> = catch_panic(|| {
            line = line!() + 1;
            inner = catch_panic(|| panic!("inner"));
            assert_eq!(inner, at("inner", line));
            line = line!() + 1;
            panic!("outer");
        });

        assert_eq!(inner, at("inner", line - 3));
        assert_eq!(outer, at("outer", line));
    }

    #[test]
    fn caught_panic_source_locations_start_fresh_in_each_catch() {
        let first_line = line!() + 1;
        let first: Result<(), String> = catch_panic(|| panic!("first"));
        let second_line = line!() + 1;
        let second: Result<(), String> = catch_panic(|| panic!("second"));
        assert_eq!(first, at("first", first_line));
        assert_eq!(second, at("second", second_line));
    }

    #[test]
    fn caught_panic_source_locations_stay_on_their_thread() {
        let both = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let left_line = line!() + 4;
            let left = scope.spawn(|| {
                catch_panic(|| {
                    both.wait();
                    panic!("left")
                })
            });

            let right_line = line!() + 4;
            let right = scope.spawn(|| {
                catch_panic(|| {
                    both.wait();
                    panic!("right")
                })
            });

            (
                (left.join().unwrap(), left_line),
                (right.join().unwrap(), right_line),
            )
        });

        assert_eq!(left.0, at("left", left.1));
        assert_eq!(right.0, at("right", right.1));
    }

    #[test]
    fn a_replaced_file_keeps_its_mode_and_leaves_no_temp() {
        let scratch = Scratch::new("format-mode");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        for mode in [0o640, 0o755] {
            fs::write(&file, SPREAD).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();

            assert!(!fix(&file).failed);
            assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
            assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, mode);
            assert_eq!(listing(dir), ["a.ts"]);
        }
    }

    fn written(formatted: &Formatted) -> Vec<&str> {
        formatted
            .findings
            .ordered()
            .filter(|located| located.finding.rule == Rule::Write)
            .map(|located| located.finding.message.as_str())
            .collect()
    }

    #[test]
    fn a_file_edited_after_the_read_keeps_the_edit() {
        let scratch = Scratch::new("format-raced");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();

        let formatted = fix_after(&file, |file| fs::write(file, "edited\n").unwrap());
        assert!(formatted.failed);
        assert!(formatted.rewritten.is_empty());
        assert_eq!(written(&formatted), [CHANGED]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited\n");
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[test]
    fn an_edit_keeping_size_and_mtime_is_still_kept() {
        let scratch = Scratch::new("format-raced-same");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        let edited = SPREAD.replace("log", "use");

        let formatted = fix_after(&file, |file| {
            let modified = fs::metadata(file).unwrap().modified().unwrap();
            fs::write(file, &edited).unwrap();
            fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(modified)
                .unwrap();

            let now = fs::metadata(file).unwrap();
            assert_eq!(now.len(), SPREAD.len() as u64);
            assert_eq!(now.modified().unwrap(), modified);
        });

        assert_eq!(written(&formatted), [CHANGED]);
        assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    }

    #[test]
    fn a_hard_linked_file_edited_after_the_read_keeps_the_edit() {
        let scratch = Scratch::new("format-raced-link");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        let twin = dir.join("b.txt");
        fs::write(&file, SPREAD).unwrap();
        fs::hard_link(&file, &twin).unwrap();

        let formatted = fix_after(&file, |file| fs::write(file, "edited\n").unwrap());
        assert!(formatted.failed);
        assert_eq!(written(&formatted), [CHANGED]);
        assert_eq!(fs::read_to_string(&twin).unwrap(), "edited\n");
    }

    #[test]
    fn a_hard_link_stays_shared() {
        let scratch = Scratch::new("format-link");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        let twin = dir.join("b.txt");
        fs::write(&file, SPREAD).unwrap();
        fs::hard_link(&file, &twin).unwrap();

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&twin).unwrap(), SPACED);
        assert_eq!(
            fs::metadata(&file).unwrap().ino(),
            fs::metadata(&twin).unwrap().ino()
        );
    }

    #[test]
    fn a_read_only_directory_is_written_in_place() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let scratch = Scratch::new("format-locked");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();

        let formatted = fix(&file);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!formatted.failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_eq!(listing(dir), ["a.ts"]);
    }

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    #[cfg(target_os = "macos")]
    fn set_attribute(path: &Path, name: &CString, value: &[u8]) {
        let set = unsafe {
            libc::setxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };

        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    #[cfg(target_os = "linux")]
    fn set_attribute(path: &Path, name: &CString, value: &[u8]) {
        let set = unsafe {
            libc::setxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };

        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    #[cfg(target_os = "macos")]
    fn attribute(path: &Path, name: &CString) -> Vec<u8> {
        let mut value = vec![0u8; 64];
        let size = unsafe {
            libc::getxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };

        value.truncate(usize::try_from(size).unwrap_or(0));
        value
    }

    #[cfg(target_os = "linux")]
    fn attribute(path: &Path, name: &CString) -> Vec<u8> {
        let mut value = vec![0u8; 64];
        let size = unsafe {
            libc::getxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };

        value.truncate(usize::try_from(size).unwrap_or(0));
        value
    }

    #[test]
    fn a_replaced_file_keeps_its_extended_attributes() {
        let scratch = Scratch::new("format-xattr");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        let name = CString::new("user.stanza").unwrap();
        fs::write(&file, SPREAD).unwrap();
        set_attribute(&file, &name, b"kept");
        let inode = fs::metadata(&file).unwrap().ino();

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(attribute(&file, &name), b"kept");
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_file_takes_no_acl_from_its_directory() {
        let scratch = Scratch::new("format-default-acl");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        let entries: [(u16, u16, u32); 5] = [
            (0x01, 6, u32::MAX),
            (0x02, 4, 4242),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 4, u32::MAX),
        ];

        let mut default = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            default.extend(tag.to_le_bytes());
            default.extend(perm.to_le_bytes());
            default.extend(id.to_le_bytes());
        }

        let name = CString::new("system.posix_acl_default").unwrap();
        let set = unsafe {
            libc::setxattr(
                c_path(dir).as_ptr(),
                name.as_ptr(),
                default.as_ptr().cast(),
                default.len(),
                0,
            )
        };

        if set != 0 {
            return;
        }

        let access = CString::new("system.posix_acl_access").unwrap();
        assert!(attribute(&file, &access).is_empty());

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert!(attribute(&file, &access).is_empty());
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[cfg(target_os = "macos")]
    fn change_acl(file: &Path, change: &str, entry: &str) {
        let changed = std::process::Command::new("chmod")
            .args([change, entry])
            .arg(file)
            .status()
            .unwrap();

        assert!(changed.success());
    }

    #[cfg(target_os = "macos")]
    fn acl(file: &Path) -> String {
        let listed = std::process::Command::new("ls")
            .arg("-le")
            .arg(file)
            .output()
            .unwrap();

        let listed = String::from_utf8(listed.stdout).unwrap();
        listed.lines().skip(1).collect::<Vec<_>>().join("\n")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_replaced_file_keeps_its_acl() {
        let scratch = Scratch::new("format-acl");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        change_acl(
            &file,
            "+a",
            "everyone deny writeattr,writeextattr,writesecurity",
        );
        let before = acl(&file);
        let inode = fs::metadata(&file).unwrap().ino();
        assert!(before.contains("writesecurity"), "{before}");

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(acl(&file), before);
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_whose_acl_denies_delete_is_written_in_place() {
        let scratch = Scratch::new("format-acl-delete");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        change_acl(&file, "+a", "everyone deny delete");
        let inode = fs::metadata(&file).unwrap().ino();

        let formatted = fix(&file);
        let listed = listing(dir);
        let kept = acl(&file);
        change_acl(&file, "-a", "everyone deny delete");

        assert!(!formatted.failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
        assert!(kept.contains("deny delete"), "{kept}");
        assert_eq!(listed, ["a.ts"]);
    }

    fn other_group() -> Option<libc::gid_t> {
        let mut groups = vec![0 as libc::gid_t; 256];
        let count = unsafe { libc::getgroups(256, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(count).ok()?);
        let own = unsafe { libc::getegid() };
        groups.into_iter().find(|group| *group != own)
    }

    #[test]
    fn a_file_in_another_of_the_users_groups_is_replaced_and_keeps_its_group() {
        let Some(group) = other_group() else {
            return;
        };

        let scratch = Scratch::new("format-group");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        std::os::unix::fs::chown(&file, None, Some(group)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let inode = fs::metadata(&file).unwrap().ino();

        assert!(!fix(&file).failed);
        let replaced = fs::metadata(&file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(replaced.ino(), inode);
        assert_eq!(replaced.gid(), group);
        assert_eq!(replaced.mode() & 0o7777, 0o640);
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[test]
    fn a_file_of_another_owner_is_replaced_as_root_and_keeps_its_owner() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }

        let scratch = Scratch::new("format-owner");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        std::os::unix::fs::chown(&file, Some(1000), Some(1000)).unwrap();
        let inode = fs::metadata(&file).unwrap().ino();

        assert!(!fix(&file).failed);
        let replaced = fs::metadata(&file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(replaced.ino(), inode);
        assert_eq!((replaced.uid(), replaced.gid()), (1000, 1000));
    }

    #[test]
    fn in_place_open_failure_keeps_the_file() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let scratch = Scratch::new("format-unopened");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        let finding = unwritten(write_in_place(&file, SPACED, SPREAD)).unwrap();
        assert_eq!(finding.message, "cannot write: permission denied");
        assert_eq!(fs::read_to_string(&file).unwrap(), SPREAD);
    }

    #[test]
    fn a_read_only_file_is_a_write_finding() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let scratch = Scratch::new("format-readonly");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        let formatted = fix(&file);
        assert!(formatted.failed);
        assert_eq!(written(&formatted), ["cannot write: permission denied"]);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPREAD);
    }
}
