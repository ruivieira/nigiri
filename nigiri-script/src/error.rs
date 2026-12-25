use std::io;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ScriptError {
    #[error("script {script}: invalid spec: {message}")]
    InvalidSpec { script: String, message: String },

    #[error("script {script}: invalid name '{name}': {reason}")]
    InvalidName {
        script: String,
        name: String,
        reason: String,
    },

    #[error("script {script}: duplicate tool name '{name}'")]
    DuplicateTool { script: String, name: String },

    #[error("script {script}: invalid environment variable '{name}': {reason}")]
    InvalidEnv {
        script: String,
        name: String,
        reason: String,
    },

    #[error("script {script}: failed to spawn '{command}': {source}")]
    Spawn {
        script: String,
        command: String,
        #[source]
        source: io::Error,
    },

    #[error("script {script}: handshake timed out after {timeout:?}")]
    HandshakeTimeout { script: String, timeout: Duration },

    #[error("script {script}: handshake failed: {message}")]
    Handshake { script: String, message: String },

    #[error("script {script}: invalid tool '{tool}': {message}")]
    InvalidTool {
        script: String,
        tool: String,
        message: String,
    },

    #[error("script {script}: protocol error: {message}")]
    Protocol { script: String, message: String },

    #[error("script {script}: {reason}")]
    Dead { script: String, reason: String },

    #[error("script {script}: request timed out after {timeout:?}")]
    Timeout { script: String, timeout: Duration },

    #[error("script {script}: request cancelled")]
    Cancelled { script: String },

    #[error("script {script}: tool '{tool}' returned an invalid result: {message}")]
    InvalidResult {
        script: String,
        tool: String,
        message: String,
    },

    #[error("script {script}: run returned an invalid result: {message}")]
    InvalidRunResult { script: String, message: String },

    #[error("script {script}: {message}")]
    Remote { script: String, message: String },
}

impl ScriptError {
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::InvalidSpec { message, .. }
            | Self::Protocol { message, .. }
            | Self::Handshake { message, .. }
            | Self::InvalidRunResult { message, .. }
            | Self::Remote { message, .. } => message.clone(),
            Self::Dead { reason, .. } => reason.clone(),
            Self::InvalidTool { tool, message, .. } => format!("tool '{tool}': {message}"),
            Self::InvalidName { name, reason, .. } => format!("invalid name '{name}': {reason}"),
            Self::DuplicateTool { name, .. } => format!("duplicate tool name '{name}'"),
            Self::InvalidEnv { name, reason, .. } => {
                format!("invalid environment variable '{name}': {reason}")
            }
            Self::InvalidResult { tool, message, .. } => {
                format!("tool '{tool}' returned an invalid result: {message}")
            }
            Self::Timeout { timeout, .. } => format!("timed out after {timeout:?}"),
            Self::Cancelled { .. } => "cancelled".to_owned(),
            Self::HandshakeTimeout { timeout, .. } => {
                format!("handshake timed out after {timeout:?}")
            }
            Self::Spawn {
                command, source, ..
            } => {
                format!("failed to spawn '{command}': {source}")
            }
        }
    }

    pub(crate) fn tool_message(self, script: &str, tool: &str) -> String {
        match self {
            Self::Remote { message, .. } => format!("script {script} tool '{tool}': {message}"),
            Self::Dead { reason, .. } => format!("script {script} tool '{tool}': {reason}"),
            Self::Protocol { message, .. } => {
                format!("script {script} tool '{tool}': protocol error: {message}")
            }
            Self::Timeout { timeout, .. } => {
                format!("script {script} tool '{tool}' timed out after {timeout:?}")
            }
            Self::Cancelled { .. } => format!("script {script} tool '{tool}' was cancelled"),
            Self::InvalidResult {
                script,
                tool,
                message,
            } => format!("script {script}: tool '{tool}' returned an invalid result: {message}"),
            other => format!("script {script} tool '{tool}': {}", other.detail()),
        }
    }
}
