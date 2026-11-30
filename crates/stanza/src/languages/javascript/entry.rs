use std::io;

use oxc_span::GetSpan;

use crate::directories::Directories;
use crate::engine::explain::{Opening, Verdict};
use crate::engine::model::{BracePass, Doc, Rejection};
use crate::languages::{
    BracesSetting, ConfigHold, Entry, Examined, Language, Layout, NamePattern, WidthFrom,
    WidthSetting,
};

use super::braces::{Controlled, brace_edits, openings, verdict};
use super::config::coverage::{Setting, Target};
use super::config::width::{WidthSource, formatter_width};
use super::config::{brace_decisions, braces_setting};
use super::facts::Node;
use super::scan::{examine, examine_source};

const EXTENSIONS: [&str; 8] = [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
const MINIFIED: [&str; 3] = [".js", ".mjs", ".cjs"];

pub(crate) struct JavaScript;

impl Language for JavaScript {
    const EXTENSIONS: &'static [&'static str] = &EXTENSIONS;
    const DIRECTORIES: &'static [&'static str] = &[
        "node_modules",
        "dist",
        "build",
        ".git",
        ".next",
        "out",
        "coverage",
        "migrations",
        "drizzle",
    ];
    const DECLARATIONS: &'static [NamePattern] =
        &[NamePattern::Ending(".d", &[".ts", ".mts", ".cts"])];
    const GENERATED: &'static [NamePattern] = &[
        NamePattern::Ending(".gen", &EXTENSIONS),
        NamePattern::Within(".generated."),
        NamePattern::Ending(".min", &MINIFIED),
    ];

    type Node<'a> = Node<'a>;
    type Body<'a> = Controlled<'a>;

    fn anchor(node: &Node) -> usize {
        node.anchor()
    }

    fn body_span(body: &Controlled) -> (usize, usize) {
        let span = body.block.span();
        (span.start as usize, span.end as usize)
    }

    fn body_owner(body: &Controlled) -> usize {
        body.owner
    }

    fn examine<R>(
        path: &str,
        text: &str,
        layout: Layout,
        then: impl FnOnce(&Doc, &Examined<'_, Self>, Option<String>) -> R,
    ) -> R {
        examine(path, text, layout, then)
    }

    fn examine_source<R>(
        path: &str,
        text: &str,
        layout: Layout,
        then: impl FnOnce(&Doc, &Examined<'_, Self>) -> R,
    ) -> Result<R, Rejection> {
        examine_source(path, text, layout, then)
    }

    fn brace_pass(doc: &Doc, bodies: &[Controlled], layout: Layout) -> BracePass {
        brace_edits(doc, bodies, layout)
    }

    fn openings(doc: &Doc, bodies: &[Controlled], line: usize) -> Vec<Opening> {
        openings(doc, bodies, line)
    }

    fn verdict(
        doc: &Doc,
        eligible: &[Controlled],
        offset: usize,
        at: &dyn Fn(usize) -> usize,
    ) -> Verdict {
        verdict(doc, eligible, offset, at)
    }

    fn width(path: &str, directories: &Directories) -> WidthSetting {
        let width = formatter_width(path, directories);
        let layout = width.layout();
        let source = match width.source {
            WidthSource::Config(file) => WidthFrom::Config(file),
            WidthSource::Default(formatter) => WidthFrom::Default(formatter.name()),
            WidthSource::Fallback => WidthFrom::Fallback,
        };

        WidthSetting {
            layout,
            columns_text: width.columns_text,
            source,
            unread: width.unread,
        }
    }

    fn braces(path: &str, directories: &Directories) -> BracesSetting {
        braces_setting(path, directories)
    }

    fn brace_reasons(path: &str, directories: &Directories) -> io::Result<Vec<ConfigHold>> {
        let decisions = brace_decisions(&Target::file(path), directories)?;
        let holds = decisions
            .into_iter()
            .filter(|decision| decision.setting != Setting::Off)
            .map(|decision| ConfigHold {
                enforced: decision.setting == Setting::On,
                files: decision.files,
            })
            .collect();

        Ok(holds)
    }
}

pub static ENTRY: Entry = Entry::of::<JavaScript>();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_name_matches_registered_suffixes() {
        let cases = [
            ("a.gen.ts", true),
            ("a.gen.jsx", true),
            ("b.min.js", true),
            ("b.min.mjs", true),
            ("b.min.cjs", true),
            ("x.generated.ts", true),
            ("regen.ts", false),
            ("admin.mjs", false),
            ("min.js", false),
            ("gen.cjs", false),
            ("b.min.ts", false),
            ("b.min.jsx", false),
            ("bundle.min.ts", false),
        ];

        for (name, generated) in cases {
            assert_eq!(ENTRY.skips_name(name, false), generated, "{name}");
        }
    }

    #[test]
    fn minified_names_cover_every_registered_js_extension() {
        let js: Vec<&str> = EXTENSIONS
            .into_iter()
            .filter(|extension| extension.ends_with("js"))
            .collect();

        assert_eq!(MINIFIED.to_vec(), js);
    }

    #[test]
    fn declaration_files_stay_skipped_when_keeping_generated() {
        for name in ["a.d.ts", "a.d.mts", "a.d.cts"] {
            assert!(ENTRY.skips_name(name, true), "{name}");
        }

        assert!(!ENTRY.skips_name("a.gen.ts", true));
    }
}
