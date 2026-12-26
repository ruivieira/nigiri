//! IPC script tool plugins that speak newline-delimited JSON over stdio.

mod error;
mod protocol;
mod server;
mod tool;

pub use error::ScriptError;
pub use protocol::{
    MAX_SCRIPT_NAME_LEN, MAX_TOOL_NAME_LEN, NIGIRI_ENV_PREFIX, ScriptRunOutput, is_valid_env_name,
    is_valid_script_name, is_valid_tool_name,
};
pub use server::{ScriptServer, ScriptSpec, ScriptSummary};
