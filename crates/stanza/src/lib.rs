use std::ffi::OsString;
use std::process::ExitCode;

use cli::{Io, command, execute, working_directory};
use pool::on_largest_stack;
use signals::{defer_interrupts, exit_unless_interrupted, survive_size_limit};

#[cfg(test)]
mod allocations;
mod cli;
mod dev;
mod directories;
mod engine;
mod failure;
mod files;
mod format;
#[cfg(fuzzing)]
pub mod fuzzing;
mod hook;
mod languages;
mod memo;
mod os;
mod panic;
mod paths;
mod pool;
mod session;
mod signals;
mod stack;
#[cfg(test)]
mod testing;
mod text;
mod write;

pub fn main() -> ExitCode {
    survive_size_limit();

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();

    let agent_hooks = std::env::var("AGENT_HOOKS").ok();
    let command = command(&args, agent_hooks.as_deref());
    let cwd = working_directory();

    let work = |stack| {
        let mut io = Io::system(cwd.clone(), stack, |name| std::env::var_os(name));
        execute(&command, &mut io)
    };

    let code = if command.parses_source() {
        defer_interrupts();
        on_largest_stack(work)
    } else {
        work(None)
    };

    exit_unless_interrupted();
    ExitCode::from(code as u8)
}

pub fn dev_main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let cwd = std::env::current_dir()
        .expect("the working directory is readable")
        .to_string_lossy()
        .into_owned();

    ExitCode::from(on_largest_stack(|_| dev::run(&args, &cwd)))
}
