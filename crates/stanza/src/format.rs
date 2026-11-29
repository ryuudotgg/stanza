use std::fs;
use std::os::unix::fs::MetadataExt;

use crate::engine::rules::Rule;
use crate::engine::types::{
    Braces, FileFindings, FileResult, Finding, Fixed, Located, Mode, compare_in_file,
};
use crate::files::{Changed, is_generated_header};
use crate::languages::{BraceRule, Settings, source_entry};
use crate::os::reason;
use crate::panic::catch_panic;
use crate::write::write_fixed;

pub type Decoded = Result<String, String>;

const BOM: char = '\u{feff}';

pub fn decode(bytes: Vec<u8>) -> Decoded {
    String::from_utf8(bytes).map_err(|_| "not valid UTF-8, left untouched".to_owned())
}

pub fn without_mark(text: &str) -> &str {
    text.strip_prefix(BOM).unwrap_or(text)
}

#[derive(Default)]
pub struct Unread {
    pub braces: Vec<String>,
    pub width: Vec<String>,
}

pub fn format_text(
    path: &str,
    text: &str,
    mode: Mode,
    braces: Option<Braces>,
    unread: &mut Unread,
    lines: Option<Changed>,
) -> FileResult {
    let body = without_mark(text);
    let mark = &text[..text.len() - body.len()];
    let entry = source_entry(path);
    let width = entry.width(path);
    unread.width.extend(width.unread.iter().cloned());
    let mut braces = entry.braces(path, braces);
    if let BraceRule::Config(setting) = &mut braces {
        unread.braces.append(&mut setting.unread);
    }

    let settings = Settings { width, braces };
    let mut result = entry.format(path, body, mode, &settings, lines);
    if let Some(fixed) = &mut result.fixed
        && !mark.is_empty()
    {
        fixed.text.insert_str(0, mark);
    }

    result
}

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
        } else if let Some(unwritten) = write_fixed(&path, &fixed, read) {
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
    use super::*;
    use crate::cli::printed;
    use crate::testing::docs::{PANIC, PATH, at_page_origin, before_summary, output_fence};

    #[test]
    fn a_path_outside_the_registry_formats_as_javascript() {
        let text = "function f() {\n  a();\n\n\n  b();\n}\n";
        let fixed = |path: &str| {
            format_text(
                path,
                text,
                Mode::Fix,
                Some(Braces::Off),
                &mut Unread::default(),
                None,
            )
            .fixed
            .map(|fixed| fixed.text)
        };

        assert_eq!(fixed("case.TS"), fixed("case.ts"));
        assert_eq!(fixed("scratch"), fixed("case.ts"));
        assert_eq!(
            fixed("case.ts").as_deref(),
            Some("function f() {\n  a();\n  b();\n}\n")
        );
    }

    #[test]
    fn a_panic_names_the_file_it_left_untouched() {
        let outcome = crashed("a.ts".to_owned(), "boom", Unread::default());
        assert_eq!(
            outcome.crashed.as_deref(),
            Some("internal error on a.ts, left untouched: boom")
        );
    }

    fn crash_printed() -> (String, String) {
        let line = line!() + 1;
        let panic = catch_panic(|| panic!("{PANIC}")).unwrap_err();
        let panic = at_page_origin(&panic, file!(), line);
        let outcome = crashed(PATH.to_owned(), &panic, Unread::default());
        printed(&merge_outcomes(vec![outcome]), None)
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
}
