//! IPC script tool plugins that speak newline-delimited JSON over stdio.

mod error;
mod protocol;
mod server;
mod tool;

pub use error::ScriptError;
pub use protocol::ScriptRunOutput;
pub use server::{ScriptServer, ScriptSpec, ScriptSummary};
