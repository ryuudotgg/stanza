mod args;
mod explain;
pub(crate) mod failure;
mod hook;
mod io;
mod look;
mod report;
mod run;
pub mod usage;

use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use crate::engine::rules::RULES;
use crate::os::reason;
use crate::panic::catch_panic;
use crate::session::RunSession;
use args::Source;
use explain::run_explain;
use failure::invalid_name;
use hook::{HookExit, run_hook};
use io::{Lost, Tone, Unwritten};
use run::{run_changed, run_paths, run_staged, run_stdin};
use usage::{FLAGS, REGISTRATIONS, SEE_HELP, json, table, usage};

pub use args::{Command, command};
pub use io::{Io, Program};

pub const VERSION: &str = env!("STANZA_VERSION");

pub const COMMIT: Option<&str> = option_env!("STANZA_COMMIT");

pub fn working_directory() -> Result<String, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {}", reason(&error)))?;

    cwd.into_os_string().into_string().map_err(|cwd| {
        format!(
            "cannot use the working directory, its {}",
            invalid_name(cwd.as_bytes())
        )
    })
}

pub fn version_line(version: &str, commit: Option<&str>) -> String {
    match commit {
        Some(commit) => format!("stanza {version} ({commit})\n"),
        None => format!("stanza {version}\n"),
    }
}

fn help() -> String {
    let rows: Vec<[&str; 3]> = RULES
        .iter()
        .map(|entry| {
            let kind = if entry.fixable { "fix" } else { "check" };
            [entry.rule.id(), kind, entry.summary]
        })
        .collect();

    let registrations = REGISTRATIONS.iter().flat_map(|registration| {
        let heading = format!(
            "{} {}:",
            registration.client,
            registration.files.join(" or ")
        );
        [vec![String::new(), heading], json(&registration.settings())].concat()
    });

    [
        usage(),
        vec![String::new(), "Flags:".to_owned()],
        table(&FLAGS),
        registrations.collect(),
        vec![String::new(), "Rules:".to_owned()],
        table(&rows),
    ]
    .concat()
    .join("\n")
}

pub fn execute(command: &Command, io: &mut Io) -> i32 {
    let program = command.runs();
    let code = catch_panic(|| dispatch(command, io)).unwrap_or_else(|panic| {
        io.error(program, format_args!("internal error: {panic}"));
        program.failure_code()
    });

    let flushed = io.stdout.flush();
    io.record(flushed, Lost::Results);

    let Some(Unwritten { error, lost }) = &io.unwritten else {
        return code;
    };

    let (tone, code) = match lost {
        Lost::Notice => (Tone::Notice, code),
        Lost::Results => (Tone::Error, program.failure_code()),
    };

    let line = Program::Stanza.line(
        tone,
        io.look.stderr,
        format_args!("cannot write output: {}", reason(error)),
    );

    let _ = writeln!(io.stderr, "{line}");
    code
}

fn dispatch(command: &Command, io: &mut Io) -> i32 {
    match command {
        Command::Help => {
            io.out(format!("{}\n", help()).as_bytes());
            0
        }
        Command::Version => {
            io.out(version_line(VERSION, COMMIT).as_bytes());
            0
        }
        Command::HookOff => HookExit::Done.code(),
        Command::Usage { program, error } => {
            io.error(*program, error);
            io.warn(SEE_HELP);
            program.failure_code()
        }
        Command::Hook(flags) => run_hook(flags, io).code(),
        Command::Explain(args) => run_explain(args, io, &RunSession::start()),
        Command::Format(args) => {
            let session = RunSession::start();
            match &args.source {
                Source::Paths { paths, non_utf8 } => run_paths(paths, non_utf8, args, io, &session),
                Source::Changed { hunks } => run_changed(*hunks, args, io, &session),
                Source::Staged { hunks } => run_staged(*hunks, args, io, &session),
                Source::Stdin(input) => run_stdin(input, args, io, &session),
            }
        }
    }
}

fn required_cwd(io: &mut Io) -> Option<String> {
    match io.cwd.clone() {
        Ok(cwd) => Some(cwd),
        Err(error) => {
            io.error(Program::Stanza, error);
            None
        }
    }
}

fn resolving_cwd<'a>(io: &mut Io, inputs: impl IntoIterator<Item = &'a [u8]>) -> Option<String> {
    let base = resolved_cwd(&io.cwd, inputs);
    if let Err(error) = &base {
        io.error(Program::Stanza, error);
    }

    base.ok()
}

fn resolved_cwd<'a>(
    cwd: &Result<String, String>,
    inputs: impl IntoIterator<Item = &'a [u8]>,
) -> Result<String, String> {
    if inputs.into_iter().all(|input| input.starts_with(b"/")) {
        return Ok(cwd.clone().unwrap_or_else(|_| "/".to_owned()));
    }

    cwd.clone()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::printed;
