#[cfg(test)]
mod allocations;
pub mod cli;
pub mod directories;
pub mod engine;
pub mod files;
pub mod format;
pub mod hook;
pub mod languages;
pub mod memo;
mod os;
pub mod panic;
pub mod paths;
pub mod pool;
pub mod signals;
#[cfg(test)]
mod testing;
pub mod text;
mod write;
