use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

use super::args::Arguments;
use super::failure::{Spelling, format_inputs, invalid_lines, lines, merge_outcomes, sentence};
use super::io::Stream;
use super::report::{
    Report, Scope, empty_lines, empty_message, printed_path, repair_lines, status, summary_line,
    warn_crashed, warn_submodules, warn_unread,
};
use super::{Io, Program, required_cwd, resolved_cwd, resolving_cwd};
use crate::engine::rules::Rule;
use crate::engine::types::Mode;
use crate::failure::Failure;
use crate::files::{
    Caller, Changed, EmptyReason, GIT_MISSING, Location, PathSelection, Repositories, Seen,
    StdinTarget, Targets, collect_changed, collect_files, collect_staged, empty_reasons,
    locate_changed, non_utf8_arguments, non_utf8_reason, stdin_target,
};
use crate::format::{
    Formatted, Input, Outcome, Run, Unread, decode, format_file, hard_linked, read_text,
};
use crate::os::reason;
use crate::paths::quoted;
use crate::pool::{cores, run_pooled, worker_count};
use crate::session::RunSession;

pub(crate) fn run_stdin(input: &str, args: &Arguments, io: &mut Io, session: &RunSession) -> i32 {
    let source = match (io.stdin)() {
        Ok(source) => source,
        Err(error) => {
            let message = format!("cannot read stdin: {}", reason(&error));
            return stdin_failure(input, &[], message, args, io);
        }
    };

    let base = match resolved_cwd(&io.cwd, [input.as_bytes()]) {
        Ok(base) => base,
        Err(error) => return stdin_failure(input, &source, error, args, io),
    };

    let spelling = Spelling::new(None, io.cwd.as_deref().ok()).quoting_typed();
    let target = stdin_target(input, &base, &mut session.repositories());
    let (path, errors) = match target {
        StdinTarget::Format { path, .. } => (Some(path), Vec::new()),
        StdinTarget::Skip(_) => (None, Vec::new()),
        StdinTarget::Failed(failure) if args.mode == Mode::Fix => {
            let message = sentence(&failure, &spelling);
            return stdin_failure(input, &source, message, args, io);
        }
        StdinTarget::Failed(failure) => (None, vec![sentence(&failure, &spelling)]),
    };

    let echo = (args.mode == Mode::Fix).then(|| source.clone());
    let run = Run {
        mode: args.mode,
        braces: args.braces,
        write: false,
        directories: &session.directories,
    };

    let mut outcome = path.map(|path| {
        let input = Input {
            output: printed_path(&path, io.cwd.as_deref().ok()),
            path,
            text: decode(source),
            lines: None,
        };

        format_file(input, &run)
    });

    let kept = outcome.as_mut().and_then(|outcome| outcome.kept.take());
    let formatted = merge_outcomes(outcome.into_iter().collect());
    let stream = match echo {
        Some(echo) => {
            io.out(kept.as_ref().map_or(&echo[..], String::as_bytes));
            Stream::Stderr
        }
        None => Stream::Stdout,
    };

    io.findings(stream, &formatted.findings, Report::piped(args.json));

    if !(args.mode == Mode::Fix && args.json) {
        warn_crashed(io, Program::Stanza, &formatted.crashed);
        let cwd = io.cwd.clone().ok();
        warn_unread(io, Program::Stanza, cwd.as_deref(), &formatted.unread);
    }

    for error in &errors {
        io.error(Program::Stanza, error);
    }

    status(&errors, &formatted)
}

fn stdin_failure(input: &str, echo: &[u8], message: String, args: &Arguments, io: &mut Io) -> i32 {
    if args.mode == Mode::Fix {
        io.out(echo);
    }

    if args.mode == Mode::Fix && args.json {
        let failure = Outcome::failure(input.to_owned(), Rule::Error, message, Unread::default());
        let failure = merge_outcomes(vec![failure]);
        io.findings(Stream::Stderr, &failure.findings, Report::Json);
    } else {
        io.error(Program::Stanza, message);
    }

    2
}

pub(crate) fn run_paths(
    paths: &[String],
    non_utf8: &[OsString],
    args: &Arguments,
    io: &mut Io,
    session: &RunSession,
) -> i32 {
    if paths.iter().any(String::is_empty) {
        io.error(
            Program::Stanza,
            "\"\" is not a path, pass . for the current folder",
        );
        return 2;
    }

    let names = paths.iter().map(String::as_bytes);
    let raw_names = non_utf8.iter().map(|name| name.as_bytes());

    let Some(base) = resolving_cwd(io, names.chain(raw_names)) else {
        return 2;
    };

    let mut repositories = session.repositories();
    let mut selected = collect_files(paths, &base, false, &mut repositories);
    let arguments = non_utf8_arguments(non_utf8, &base, &mut repositories);
    selected.failures.extend(arguments.failures);
    selected.non_utf8_names.extend(arguments.names);
    selected.opted_out |= arguments.arguments.iter().any(|seen| seen.opted_out);

    let non_utf8 = non_utf8.iter().map(|path| quoted(path.as_bytes()));
    let named: Vec<String> = paths.iter().cloned().chain(non_utf8).collect();
    let selection_base = base.clone();
    let explanation = Explanation {
        paths: paths.to_vec(),
        base,
        boundaries: PathSelection {
            arguments: std::mem::take(&mut selected.arguments),
            submodules: selected.submodules.clone(),
            nested: std::mem::take(&mut selected.nested),
            ..PathSelection::default()
        },
        non_utf8: arguments.arguments,
        named,
        cwd: io.cwd.clone().ok(),
        repositories,
    };

    let selected_nothing = selected.files.is_empty()
        && selected.failures.is_empty()
        && selected.non_utf8_names.is_empty();

    let (empty, generated) = if selected_nothing {
        let empty = explanation.lines(false).unwrap_or_else(|failure| {
            selected.failures.push(failure);
            Vec::new()
        });

        (empty, None)
    } else {
        let generated: Box<dyn FnOnce() -> Vec<String>> = Box::new(|| explanation.generated());
        (Vec::new(), Some(generated))
    };

    if !session.git.has_git() {
        io.notice(Program::Stanza, GIT_MISSING);
    }

    let cwd = io.cwd.clone().ok();
    let spelling = Spelling::new(Some(&selection_base), cwd.as_deref());
    let selected = Ok((selected, empty));
    format_selected(selected, &spelling, generated, args, io, session)
}

struct Explanation {
    paths: Vec<String>,
    base: String,
    boundaries: PathSelection,
    non_utf8: Vec<Seen>,
    named: Vec<String>,
    cwd: Option<String>,
    repositories: Repositories,
}

impl Explanation {
    fn lines(mut self, header_generated: bool) -> Result<Vec<String>, Failure> {
        let reasons = empty_reasons(
            &self.paths,
            &self.base,
            &self.boundaries,
            &mut self.repositories,
        )?;

        let non_utf8: Vec<_> = self
            .non_utf8
            .iter()
            .map(|seen| Some(non_utf8_reason(seen, &mut self.repositories)))
            .collect();

        let seen = self.boundaries.arguments.iter().chain(&self.non_utf8);
        let reasons: Vec<_> = reasons
            .into_iter()
            .chain(non_utf8)
            .zip(seen)
            .map(|(reason, seen)| match reason {
                _ if header_generated && seen.kept => Some(EmptyReason::Generated),
                reason => reason,
            })
            .collect();

        let nested = &self.boundaries.nested;
        Ok(empty_lines(
            &self.named,
            &reasons,
            nested,
            self.cwd.as_deref(),
        ))
    }

    fn generated(self) -> Vec<String> {
        let fallback = empty_message(EmptyReason::Generated, &self.named);
        self.lines(true).unwrap_or_else(|_| vec![fallback])
    }
}

pub(crate) fn run_changed(hunks: bool, args: &Arguments, io: &mut Io, session: &RunSession) -> i32 {
    let Some(base) = required_cwd(io) else {
        return 2;
    };

    let selected = select_changed(&base, hunks, session).map(|selected| (selected, Vec::new()));
    let spelling = Spelling::new(Some(&base), Some(&base));
    format_selected(selected, &spelling, None, args, io, session)
}

fn select_changed(base: &str, hunks: bool, session: &RunSession) -> Result<PathSelection, Failure> {
    let mut repositories = session.repositories();
    let caller = Caller::Cli;
    let location = locate_changed(Targets::Directory(base), caller, hunks, &mut repositories)
        .pop()
        .map_or(Location::Outside, |(location, _)| location);

    collect_changed(location, &mut repositories, None, caller, hunks)
}

fn format_selected(
    selected: Result<(PathSelection, Vec<String>), Failure>,
    spelling: &Spelling,
    generated: Option<Box<dyn FnOnce() -> Vec<String>>>,
    args: &Arguments,
    io: &mut Io,
    session: &RunSession,
) -> i32 {
    let (collected, empty) = match selected {
        Ok(selected) => selected,
        Err(failure) => {
            let error = sentence(&failure, spelling);
            io.error(
                Program::Stanza,
                format_args!("file selection failed: {error}"),
            );
            return 2;
        }
    };

    let mut errors = lines(&collected.failures, spelling);
    errors.extend(invalid_lines(
        io.cwd.as_deref().ok(),
        &collected.non_utf8_names,
    ));

    let generated = generated.filter(|_| errors.is_empty());

    warn_submodules(io, &collected.submodules);
    for line in empty {
        io.notice(Program::Stanza, line);
    }

    let cwd = io.cwd.clone().ok();
    let run = Run {
        mode: args.mode,
        braces: args.braces,
        write: true,
        directories: &session.directories,
    };

    let sources = Sources {
        files: &collected.files,
        changed_lines: &collected.changed_lines,
        printed: &|path: &str| printed_path(path, cwd.as_deref()),
    };

    let (formatted, pool_warning) = format_files(sources, &run, io);
    finish_files(args, io, &formatted, &errors, pool_warning, generated)
}

pub(crate) struct Sources<'a> {
    pub(crate) files: &'a [String],
    pub(crate) changed_lines: &'a HashMap<String, Changed>,
    pub(crate) printed: &'a (dyn Fn(&str) -> String + Sync),
}

pub(crate) fn format_files(
    sources: Sources<'_>,
    run: &Run,
    io: &Io,
) -> (Formatted, Option<String>) {
    let Sources {
        files,
        changed_lines,
        printed,
    } = sources;

    let file_input = |path: &String| Input {
        path: path.clone(),
        output: printed(path),
        text: read_text(path),
        lines: changed_lines.get(path).cloned(),
    };

    let count = worker_count(files.len(), io.workers.as_deref(), cores());
    let Some(stack) = io.stack.filter(|_| count > 0) else {
        return (format_inputs(files.iter().map(file_input), run), None);
    };

    let pooled = run_pooled(
        files,
        count,
        stack,
        |path| hard_linked(path, run),
        |path| format_file(file_input(path), run),
    );

    (merge_outcomes(pooled.outcomes), pooled.unstarted)
}

pub(crate) fn finish_files(
    args: &Arguments,
    io: &mut Io,
    formatted: &Formatted,
    selection_errors: &[String],
    pool_warning: Option<String>,
    generated: Option<Box<dyn FnOnce() -> Vec<String>>>,
) -> i32 {
    if let Some(warning) = pool_warning {
        io.notice(Program::Stanza, warning);
    }

    if let Some(generated) = generated.filter(|_| formatted.only_generated()) {
        for line in generated() {
            io.notice(Program::Stanza, line);
        }
    }

    io.findings(
        Stream::Stdout,
        &formatted.findings,
        Report::styled(args.json, io.look),
    );
    warn_crashed(io, Program::Stanza, &formatted.crashed);

    for error in selection_errors {
        io.error(Program::Stanza, error);
    }

    let cwd = io.cwd.clone().ok();
    warn_unread(io, Program::Stanza, cwd.as_deref(), &formatted.unread);
    summarize(args, io, formatted, selection_errors);
    status(selection_errors, formatted)
}

fn summarize(args: &Arguments, io: &mut Io, formatted: &Formatted, errors: &[String]) {
    let Some(scope) = Scope::of(&args.source).filter(|_| !args.json) else {
        return;
    };

    if !io.results_written() {
        return;
    }

    if let Some(line) = summary_line(args.mode, scope, formatted, errors) {
        io.summary(&line);
    }
}

pub(crate) fn run_staged(hunks: bool, args: &Arguments, io: &mut Io, session: &RunSession) -> i32 {
    let Some(cwd) = required_cwd(io) else {
        return 2;
    };

    let mut collected = collect_staged(&cwd, &mut session.repositories(), hunks);
    let blobs = match &mut collected {
        Ok(staged) => {
            warn_submodules(io, &staged.submodules);
            std::mem::take(&mut staged.blobs)
        }
        Err(_) => Vec::new(),
    };

    let files = collected
        .as_ref()
        .map_or(&[][..], |staged| staged.files.as_slice());

    let inputs = files.iter().zip(blobs).map(|(file, bytes)| Input {
        path: file.path.clone(),
        output: printed_path(&file.path, Some(&cwd)),
        text: decode(bytes),
        lines: file.lines.clone(),
    });

    let run = Run {
        mode: args.mode,
        braces: args.braces,
        write: false,
        directories: &session.directories,
    };

    let formatted = format_inputs(inputs, &run);
    io.findings(
        Stream::Stdout,
        &formatted.findings,
        Report::styled(args.json, io.look),
    );
    warn_crashed(io, Program::Stanza, &formatted.crashed);

    let errors = match &collected {
        Ok(staged) => invalid_lines(Some(&cwd), &staged.non_utf8_names),
        Err(failure) => vec![sentence(failure, &Spelling::new(Some(&cwd), Some(&cwd)))],
    };

    for error in &errors {
        io.error(Program::Stanza, error);
    }

    warn_unread(io, Program::Stanza, Some(&cwd), &formatted.unread);
    if collected.is_ok() {
        summarize(args, io, &formatted, &errors);
        for line in repair_lines(&formatted.findings, files, &cwd, args.braces) {
            io.warn(&line);
        }
    }

    status(&errors, &formatted)
}
