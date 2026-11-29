const OUTPUT_PAGE: &str = include_str!("../../../../docs/content/docs/reference/output.mdx");

pub(crate) const PATH: &str = "src/load.ts";

pub(crate) const PANIC: &str = "index out of bounds";

// The page shows a panic raised in step.rs, and a test can only panic in its own file.
const PAGE_ORIGIN: &str = "crates/stanza/src/step.rs:212";

pub(crate) fn output_fence(title: &str) -> &'static str {
    let opening = format!("```text title=\"{title}\"");
    let mut open = None;
    let mut found = Vec::new();
    let mut offset = 0;
    for line in OUTPUT_PAGE.split_inclusive('\n') {
        let delimiter = line.trim();
        let marker = ["```", "~~~"]
            .into_iter()
            .find(|marker| delimiter.starts_with(marker));

        match (open, marker) {
            (None, Some(marker)) => {
                open = Some((marker, delimiter == opening, offset + line.len()));
            }
            (Some((closing, wanted, body)), _) if delimiter == closing => {
                if wanted {
                    found.push(&OUTPUT_PAGE[body..offset]);
                }

                open = None;
            }
            _ => {}
        }

        offset += line.len();
    }

    assert!(
        open.is_none(),
        "reference/output has a fence that never closes"
    );

    let [body] = found[..] else {
        panic!("reference/output has {} {title} fences", found.len());
    };

    body
}

pub(crate) fn at_page_origin(text: &str, file: &str, line: u32) -> String {
    let origin = format!(" at {file}:{line}");
    assert!(text.contains(&origin), "{text:?} names no {origin:?}");
    text.replace(&origin, &format!(" at {PAGE_ORIGIN}"))
}

pub(crate) fn before_summary(stderr: &str) -> &str {
    let lines: Vec<&str> = stderr.split_inclusive('\n').collect();
    let [line, _summary] = lines[..] else {
        panic!("{stderr:?} is not one line and the summary");
    };

    line
}
