//! Relay's engine. Nothing in this crate knows about the user interface.

pub mod buffer;
pub mod build;
pub mod complete;
pub mod document;
pub mod engine;
#[cfg(test)]
mod fault;
pub mod git;
pub mod highlight;
pub mod layout;
pub mod latex;
pub mod local;
pub mod machine;
pub mod merge;
pub mod monitor;
pub mod path;
pub mod persist;
pub mod recovery;
pub mod search;
pub mod settings;
pub mod ssh;
pub mod ssh_config;
pub mod sync;
pub mod terminal;
pub mod text;
pub mod transfer;
pub mod vault;
pub mod workspace;

pub use machine::{FsError, FsResult, Location, Machine, MachineId};
