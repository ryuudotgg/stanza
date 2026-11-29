use std::path::PathBuf;

use crate::engine::rules::Rule;
use crate::engine::types::Finding;
use crate::failure::{Cause, Failure, GitFailure, GitReply, GitResult, Listing, Named, Truncation};
use crate::format::{Findings, Formatted, Input, Outcome, Run, format_file};
use crate::os::reason;
use crate::paths::{quoted, relative, relative_bytes, shown};
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub struct Spelling<'a> {
    found_from: Option<&'a str>,
    git_from: Option<&'a str>,
    typed: Typed,
}

#[derive(Clone, Copy)]
enum Typed {
    AsTyped,
    Quoted,
}

impl<'a> Spelling<'a> {
    pub fn new(found_from: Option<&'a str>, git_from: Option<&'a str>) -> Self {
        Spelling {
            found_from,
            git_from,
            typed: Typed::AsTyped,
        }
    }

    pub(crate) fn quoting_typed(self) -> Self {
        Spelling {
            typed: Typed::Quoted,
            ..self
        }
    }
}

pub fn sentence(failure: &Failure, spelling: &Spelling) -> String {
    let named = || {
        failure
            .path
            .as_ref()
            .map(|path| spelled(path, spelling))
            .unwrap_or_default()
    };

    match &failure.cause {
        Cause::Missing(_) => format!("no such file: {}", named()),
        Cause::Unsupported => format!("not a TypeScript or JavaScript file: {}", named()),
        Cause::NotRegular => format!("not a regular file: {}", named()),
        Cause::NameNotUtf8 => {
            let path = failure.path.as_ref().map(|path| listed_as(path, spelling));
            invalid_name(&path.unwrap_or_default())
        }
        Cause::Unreadable(error) => format!("cannot read {}: {}", named(), reason(error.error())),
        Cause::Unresolved { at, error } => {
            let at = spelled(&Named::Found(at.as_bytes().to_vec()), spelling);
            format!("cannot read {at}: {}", reason(error.error()))
        }
        Cause::UnreadByGit(said) => format!("cannot read {}: {}", named(), said.to_lowercase()),
        Cause::Git(git) => git_sentence(git, spelling),
        Cause::Reply(reply) => reply_sentence(reply),
        Cause::NoGit(Listing::Changed) => {
            "--changed needs git, which was not found on PATH".to_owned()
        }
        Cause::NoGit(Listing::Staged) => {
            "--staged needs git, which was not found on PATH".to_owned()
        }
        Cause::NoRepository => "not inside a git repository".to_owned(),
        Cause::TextUnread(error) => format!("cannot read: {}", reason(error.error())),
        Cause::TextNotUtf8 => "not valid UTF-8, left untouched".to_owned(),
        Cause::Raced => "changed while stanza ran, left untouched".to_owned(),
        Cause::Unwritten {
            error,
            truncation: Truncation::NotBegun | Truncation::Restored,
        } => format!("cannot write: {}", reason(error.error())),
        Cause::Unwritten {
            error,
            truncation: Truncation::Unrestored,
        } => format!(
            "cannot write: {}, restore failed, the file may be truncated",
            reason(error.error())
        ),
    }
}

pub(crate) fn finding(failure: &Failure) -> Finding {
    let rule = match failure.cause {
        Cause::TextUnread(_) | Cause::TextNotUtf8 => Rule::Parse,
        Cause::Raced | Cause::Unwritten { .. } => Rule::Write,
        _ => Rule::Error,
    };

    Finding {
        line: 1,
        col: 1,
        rule,
        message: sentence(failure, &Spelling::new(None, None)),
    }
}

pub fn lines(failures: &[Failure], spelling: &Spelling) -> Vec<String> {
    let mut filed: Vec<(Vec<u8>, String)> = failures
        .iter()
        .filter_map(|failure| {
            let key = listed_as(failure.path.as_ref()?, spelling);
            Some((key, sentence(failure, spelling)))
        })
        .collect();

    filed.sort();
    let unfiled = failures
        .iter()
        .filter(|failure| failure.path.is_none())
        .map(|failure| sentence(failure, spelling));

    unique(
        filed
            .into_iter()
            .map(|(_, line)| line)
            .chain(unfiled)
            .collect(),
    )
}

pub(crate) fn merge_outcomes(outcomes: Vec<Outcome>) -> Formatted {
    let mut files = Vec::new();
    let mut merged = Formatted::default();
    for mut outcome in outcomes {
        outcome
            .findings
            .findings
            .extend(outcome.failure.as_ref().map(finding));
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

pub(crate) fn format_inputs(inputs: impl Iterator<Item = Input>, run: &Run) -> Formatted {
    merge_outcomes(inputs.map(|input| format_file(input, run)).collect())
}

fn unique(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

pub(crate) fn invalid_lines(cwd: Option<&str>, names: &[PathBuf]) -> Vec<String> {
    let failures: Vec<Failure> = names
        .iter()
        .map(|name| Failure::found(name.as_os_str().as_encoded_bytes(), Cause::NameNotUtf8))
        .collect();

    lines(&failures, &Spelling::new(cwd, None))
}

pub(crate) fn invalid_name(name: &[u8]) -> String {
    format!("name is not valid UTF-8: {}", quoted(name))
}

fn listed_as(named: &Named, spelling: &Spelling) -> Vec<u8> {
    match (named, spelling.found_from) {
        (Named::Typed(input), _) => input.as_bytes().to_vec(),
        (Named::Root(root), _) => root.as_bytes().to_vec(),
        (Named::Found(path) | Named::IgnoreFile(path), None) => path.clone(),
        (Named::IgnoreFile(path), Some(base)) => relative_bytes(base, path),
        (Named::Found(path), Some(base)) => {
            let listed = relative_bytes(base, path);
            if listed.is_empty() {
                b".".to_vec()
            } else {
                listed
            }
        }
    }
}

fn spelled(named: &Named, spelling: &Spelling) -> String {
    match (named, spelling.typed) {
        (Named::Typed(input), Typed::AsTyped) => input.clone(),
        (Named::Typed(input), Typed::Quoted) => shown(input).into_owned(),
        _ => {
            let listed = listed_as(named, spelling);
            String::from_utf8(listed).unwrap_or_else(|error| quoted(error.as_bytes()))
        }
    }
}

fn git_sentence(git: &GitFailure, spelling: &Spelling) -> String {
    let place = match spelling.git_from {
        None => format!(" in {}", git.dir),
        Some(base) => match relative(base, &git.dir) {
            shown if shown.is_empty() => String::new(),
            shown => format!(" in {shown}"),
        },
    };

    let ended = match &git.result {
        GitResult::Broke(error) => reason(error.error()),
        GitResult::Exited {
            said: Some(said), ..
        }
        | GitResult::Killed {
            said: Some(said), ..
        } => said.clone(),
        GitResult::Exited { code, said: None } => format!("exit {code}"),
        GitResult::Killed { signal, said: None } => format!("killed by signal {signal}"),
    };

    format!("git {} failed{place}: {ended}", git.subcommand)
}

fn reply_sentence(reply: &GitReply) -> String {
    match reply {
        GitReply::DiffSections => {
            "git diff section count differs from the changed file count".to_owned()
        }
        GitReply::BlobUnread(id) => format!("git cat-file cannot read blob {id}"),
        GitReply::AttrSourceUnsupported(_) => "git cat-file failed: --attr-source is unsupported; staged files whose conversion attributes differ from the working tree need git 2.41 or later".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use crate::cli::io::{Program, Tone};
    use crate::cli::look::Look;
    use crate::cli::report::{Report, write_findings};
    use crate::cli::tests::{run_cli, stdin, test_io};
    use crate::engine::types::FileFindings;
    use crate::failure::OsError;
    use crate::format::Unread;
    use crate::hook::block_reason;
    use crate::testing::scratch::Scratch;

    struct Framed {
        row: String,
        notice: String,
        entry: String,
    }

    fn written(findings: &Findings, report: Report) -> String {
        let mut out = Vec::new();
        write_findings(&mut out, findings, report).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn framed(findings: &Findings, line: &str) -> Framed {
        let stderr = Look::default().stderr;
        Framed {
            row: written(findings, Report::piped(false)),
            notice: format!("{}\n", Program::Hook.line(Tone::Error, stderr, line)),
            entry: written(findings, Report::Json),
        }
    }

    fn file_failure(path: &str, cause: Cause) -> (Framed, String) {
        let failure = Failure::found(format!("/repo/{path}"), cause);
        let outcome = Outcome {
            findings: FileFindings {
                path: path.to_owned(),
                findings: Vec::new(),
            },
            failure: Some(failure.clone()),
            failed: true,
            ..Outcome::default()
        };

        let merged = merge_outcomes(vec![outcome]);
        let reason = block_reason(&merged.findings, &[]).unwrap();
        (framed(&merged.findings, &finding(&failure).message), reason)
    }

    fn selection_failure(input: &str, failure: &Failure, spelling: &Spelling) -> Framed {
        let line = sentence(failure, spelling);
        let outcome = Outcome::failure(
            input.to_owned(),
            Rule::Error,
            line.clone(),
            Unread::default(),
        );
        framed(&merge_outcomes(vec![outcome]).findings, &line)
    }

    fn entry(path: &str, rule: &str, message: &str) -> String {
        format!(
            "[{{\"path\":\"{path}\",\"line\":1,\"col\":1,\"rule\":\"{rule}\",\"message\":\"{message}\",\"fixable\":false}}]\n"
        )
    }

    fn assert_selection(framed: &Framed, path: &str, line: &str) {
        assert_eq!(framed.row, format!("{path}:1:1: error: {line}\n"));
        assert_eq!(framed.notice, format!("stanza hook: {line}\n"));
        assert_eq!(framed.entry, entry(path, "error", line));
    }

    fn assert_file(framed: &(Framed, String), path: &str, rule: &str, line: &str) {
        let (framed, reason) = framed;
        assert_eq!(framed.row, format!("{path}:1:1: {rule}: {line}\n"));
        assert_eq!(framed.notice, format!("stanza hook: {line}\n"));
        assert_eq!(framed.entry, entry(path, rule, line));
        assert!(
            reason.starts_with(&format!(
                "These need a hand fix in the files you changed:\n\n{path}\n  line 1: {line} ({rule})\n\n"
            )),
            "{reason}"
        );
    }

    fn paths() -> Spelling<'static> {
        Spelling::new(Some("/repo"), Some("/repo"))
    }

    #[test]
    fn failure_render_missing_path() {
        let failure = Failure::typed("absent.ts", Cause::Missing(OsError::os(libc::ENOENT)));
        let framed = selection_failure("absent.ts", &failure, &paths());
        assert_selection(&framed, "absent.ts", "no such file: absent.ts");
    }

    #[test]
    fn failure_render_unsupported_file() {
        let failure = Failure::typed("notes.md", Cause::Unsupported);
        let stdin = Spelling::new(None, None).quoting_typed();
        let framed = selection_failure("notes.md", &failure, &stdin);
        assert_selection(
            &framed,
            "notes.md",
            "not a TypeScript or JavaScript file: notes.md",
        );
    }

    #[test]
    fn failure_render_read_permission_denied() {
        let denied = || OsError::os(libc::EACCES);
        let locked = Failure::found("/repo/locked", Cause::Unreadable(denied()));
        let framed = selection_failure("locked", &locked, &paths());
        assert_selection(&framed, "locked", "cannot read locked: permission denied");

        let read = file_failure("noread.ts", Cause::TextUnread(denied()));
        assert_file(
            &read,
            "noread.ts",
            "parse",
            "cannot read: permission denied",
        );
    }

    #[test]
    fn failure_render_invalid_utf8() {
        let framed = file_failure("bad.ts", Cause::TextNotUtf8);
        assert_file(
            &framed,
            "bad.ts",
            "parse",
            "not valid UTF-8, left untouched",
        );
    }

    #[test]
    fn failure_render_name_not_utf8() {
        let name = PathBuf::from(OsStr::from_bytes(b"/repo/web/b\xff.ts"));
        let lines = invalid_lines(Some("/repo/web"), &[name]);
        assert_eq!(lines, ["name is not valid UTF-8: \"b\\377.ts\""]);

        let failure = Failure::found(b"/repo/web/b\xff.ts", Cause::NameNotUtf8);
        let framed = selection_failure("b.ts", &failure, &Spelling::new(Some("/repo"), None));
        assert_eq!(
            framed.row,
            "b.ts:1:1: error: name is not valid UTF-8: \"web/b\\377.ts\"\n"
        );
        assert_eq!(
            framed.notice,
            "stanza hook: name is not valid UTF-8: \"web/b\\377.ts\"\n"
        );
        assert_eq!(
            framed.entry,
            entry(
                "b.ts",
                "error",
                "name is not valid UTF-8: \\\"web/b\\\\377.ts\\\""
            )
        );
    }

    #[test]
    fn not_utf8_names_print_in_the_byte_order_of_the_printed_path() {
        let name = |bytes: &[u8]| PathBuf::from(OsStr::from_bytes(bytes));
        let names = [
            name(b"/repo/web/b\xff.ts"),
            name(b"/repo/zzz/a\xff.ts"),
            name(b"/repo/web/b\xff.ts"),
        ];

        assert_eq!(
            invalid_lines(Some("/repo/web"), &names),
            [
                "name is not valid UTF-8: \"../zzz/a\\377.ts\"",
                "name is not valid UTF-8: \"b\\377.ts\"",
            ]
        );
    }

    #[test]
    fn failure_render_raced_edit() {
        let framed = file_failure("a.ts", Cause::Raced);
        assert_file(
            &framed,
            "a.ts",
            "write",
            "changed while stanza ran, left untouched",
        );
    }

    #[test]
    fn failure_render_in_place_write_whose_restore_failed() {
        let unwritten = |truncation| Cause::Unwritten {
            error: OsError::os(libc::ENOSPC),
            truncation,
        };

        let framed = file_failure("a.ts", unwritten(Truncation::Unrestored));
        let line =
            "cannot write: no space left on device, restore failed, the file may be truncated";
        assert_file(&framed, "a.ts", "write", line);

        for truncation in [Truncation::NotBegun, Truncation::Restored] {
            let framed = file_failure("ro.ts", unwritten(truncation));
            assert_file(
                &framed,
                "ro.ts",
                "write",
                "cannot write: no space left on device",
            );
        }
    }

    #[test]
    fn failure_render_git_killed_by_a_signal() {
        let killed = |dir: &str| {
            Failure::bare(Cause::Git(GitFailure {
                subcommand: "ls-files".to_owned(),
                dir: dir.to_owned(),
                result: GitResult::Killed {
                    signal: 9,
                    said: None,
                },
            }))
        };

        let framed = selection_failure(".", &killed("/repo"), &paths());
        assert_selection(&framed, ".", "git ls-files failed: killed by signal 9");

        let in_sub = sentence(&killed("/repo/sub"), &paths());
        assert_eq!(in_sub, "git ls-files failed in sub: killed by signal 9");

        let unplaced = sentence(&killed("/repo/sub"), &Spelling::new(None, None));
        assert_eq!(
            unplaced,
            "git ls-files failed in /repo/sub: killed by signal 9"
        );
    }

    #[test]
    fn failure_render_git_results_in_their_own_words() {
        let git = |result| {
            let failure = Failure::bare(Cause::Git(GitFailure {
                subcommand: "diff".to_owned(),
                dir: "/repo".to_owned(),
                result,
            }));
            sentence(&failure, &paths())
        };

        assert_eq!(
            git(GitResult::Exited {
                code: 128,
                said: Some("fatal: boom".to_owned())
            }),
            "git diff failed: fatal: boom"
        );
        assert_eq!(
            git(GitResult::Exited {
                code: 3,
                said: None
            }),
            "git diff failed: exit 3"
        );
        assert_eq!(
            git(GitResult::Broke(OsError::os(libc::EAGAIN))),
            "git diff failed: resource temporarily unavailable"
        );
    }

    #[test]
    fn failure_render_a_missing_argument_lands_on_stderr() {
        let scratch = Scratch::new("failure-render-absent");
        let (mut io, stdout, stderr) = test_io();
        io.cwd = Ok(scratch.path().to_owned());
        let code = run_cli(io, &["--check", "absent.ts"]);
        assert_eq!(code, 2);
        assert_eq!(stdout.take_text(), "");
        assert_eq!(stderr.take_text(), "stanza: no such file: absent.ts\n");
    }

    #[test]
    fn failure_render_a_stdin_target_lands_on_its_streams() {
        let (mut io, stdout, stderr) = test_io();
        io.stdin = stdin("text\n");
        let code = run_cli(io, &["--fix", "--json", "--stdin", "notes.md"]);
        assert_eq!(code, 2);
        assert_eq!(stdout.take_text(), "text\n");
        assert_eq!(
            stderr.take_text(),
            entry(
                "notes.md",
                "error",
                "not a TypeScript or JavaScript file: notes.md"
            )
        );

        let (mut io, stdout, stderr) = test_io();
        io.stdin = stdin("text\n");
        let code = run_cli(io, &["--check", "--stdin", "notes.md"]);
        assert_eq!(code, 2);
        assert_eq!(stdout.take_text(), "");
        assert_eq!(
            stderr.take_text(),
            "stanza: not a TypeScript or JavaScript file: notes.md\n"
        );
    }

    #[test]
    fn failure_render_other_selection_kinds() {
        let fifo = Failure::typed("fifo.ts", Cause::NotRegular);
        let framed = selection_failure("fifo.ts", &fifo, &paths());
        assert_selection(&framed, "fifo.ts", "not a regular file: fifo.ts");

        let unread = Failure::found(
            "/repo/c?r",
            Cause::UnreadByGit("Permission denied".to_owned()),
        );
        let framed = selection_failure("c?r", &unread, &paths());
        assert_selection(&framed, "c?r", "cannot read c?r: permission denied");

        let replies = [
            (
                GitReply::DiffSections,
                "git diff section count differs from the changed file count",
            ),
            (
                GitReply::BlobUnread("ab12".to_owned()),
                "git cat-file cannot read blob ab12",
            ),
            (
                GitReply::AttrSourceUnsupported(GitFailure {
                    subcommand: "cat-file".to_owned(),
                    dir: "/repo".to_owned(),
                    result: GitResult::Exited {
                        code: 129,
                        said: Some("error: unknown option `attr-source'".to_owned()),
                    },
                }),
                "git cat-file failed: --attr-source is unsupported; staged files whose conversion attributes differ from the working tree need git 2.41 or later",
            ),
        ];

        for (reply, line) in replies {
            let framed = selection_failure(".", &Failure::bare(Cause::Reply(reply)), &paths());
            assert_selection(&framed, ".", line);
        }

        let facts = [
            (
                Cause::NoGit(Listing::Changed),
                "--changed needs git, which was not found on PATH",
            ),
            (
                Cause::NoGit(Listing::Staged),
                "--staged needs git, which was not found on PATH",
            ),
            (Cause::NoRepository, "not inside a git repository"),
        ];

        for (cause, line) in facts {
            let framed = selection_failure(".", &Failure::bare(cause), &paths());
            assert_selection(&framed, ".", line);
        }
    }

    #[test]
    fn failure_render_an_ignore_file_keeps_its_bare_relative_spelling() {
        let unread = Failure::ignore_file("/repo", Cause::Unreadable(OsError::os(libc::EISDIR)));
        let missing = Failure::typed("!missing.ts", Cause::Missing(OsError::os(libc::ENOENT)));
        assert_eq!(
            lines(&[missing, unread], &paths()),
            ["cannot read : is a directory", "no such file: !missing.ts",]
        );
    }

    #[test]
    fn failure_render_spells_each_path() {
        let unsupported = Failure::typed("a\nb.md", Cause::Unsupported);
        assert_eq!(
            sentence(&unsupported, &paths()),
            "not a TypeScript or JavaScript file: a\nb.md"
        );
        assert_eq!(
            sentence(&unsupported, &paths().quoting_typed()),
            "not a TypeScript or JavaScript file: \"a\\nb.md\""
        );

        let denied =
            |path: &[u8]| Failure::found(path, Cause::Unreadable(OsError::os(libc::EACCES)));
        assert_eq!(
            sentence(&denied(b"/repo"), &paths()),
            "cannot read .: permission denied"
        );
        assert_eq!(
            sentence(&denied(b"/repo/x/.gitignore"), &Spelling::new(None, None)),
            "cannot read /repo/x/.gitignore: permission denied"
        );
        assert_eq!(
            sentence(&denied(b"/repo/c\xff/.gitignore"), &paths()),
            "cannot read \"c\\377/.gitignore\": permission denied"
        );

        let unresolved = Failure::typed(
            "link/a.ts",
            Cause::Unresolved {
                at: "/repo/locked".to_owned(),
                error: OsError::os(libc::EACCES),
            },
        );
        let framed = selection_failure("link/a.ts", &unresolved, &paths());
        assert_selection(
            &framed,
            "link/a.ts",
            "cannot read locked: permission denied",
        );
    }

    #[test]
    fn failure_render_keeps_listing_order() {
        let git = |said: &str| {
            Cause::Git(GitFailure {
                subcommand: "ls-files".to_owned(),
                dir: "/repo".to_owned(),
                result: GitResult::Exited {
                    code: 128,
                    said: Some(said.to_owned()),
                },
            })
        };

        let denied = || Cause::Unreadable(OsError::os(libc::EACCES));
        let failures = [
            Failure::typed("zz.ts", Cause::Missing(OsError::os(libc::ENOENT))),
            Failure::bare(git("fatal: second")),
            Failure::found("/repo/.cache", denied()),
            Failure::root("/repo", git("fatal: root")),
            Failure::found("/repo/src", denied()),
            Failure::bare(git("fatal: first")),
            Failure::typed("absent.ts", Cause::Missing(OsError::os(libc::ENOENT))),
            Failure::typed("absent.ts", Cause::Missing(OsError::os(libc::ENOENT))),
            Failure::found("/other", denied()),
        ];

        assert_eq!(
            lines(&failures, &paths()),
            [
                "cannot read ../other: permission denied",
                "cannot read .cache: permission denied",
                "git ls-files failed: fatal: root",
                "no such file: absent.ts",
                "cannot read src: permission denied",
                "no such file: zz.ts",
                "git ls-files failed: fatal: second",
                "git ls-files failed: fatal: first",
            ]
        );
    }
}
