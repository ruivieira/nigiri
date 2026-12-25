use std::sync::Arc;

use mlua::Lua;
use nigiri_lua_macro::{lua_fn, lua_table};

/// Emit a DEBUG-level log message. Useful for development and troubleshooting.
/// The message is tagged with the plugin name automatically.
///
/// @param msg string Message to log.
/// @example
/// nigiri.log.debug("loaded " .. #items .. " items")
#[lua_fn]
fn debug(_lua: &Lua, #[ctx] plugin: Arc<str>, msg: String) -> mlua::Result<()> {
    tracing::debug!(plugin = %plugin, "{msg}");
    Ok(())
}

/// Emit an INFO-level log message. Good for normal operational events.
///
/// @param msg string Message to log.
/// @example
/// nigiri.log.info("plugin initialized")
#[lua_fn]
fn info(_lua: &Lua, #[ctx] plugin: Arc<str>, msg: String) -> mlua::Result<()> {
    tracing::info!(plugin = %plugin, "{msg}");
    Ok(())
}

/// Emit a WARN-level log message. Use for recoverable problems.
///
/// @param msg string Message to log.
/// @example
/// nigiri.log.warn("config file missing, using defaults")
#[lua_fn]
fn warn(_lua: &Lua, #[ctx] plugin: Arc<str>, msg: String) -> mlua::Result<()> {
    tracing::warn!(plugin = %plugin, "{msg}");
    Ok(())
}

/// Emit an ERROR-level log message. Use for failures that need attention.
///
/// @param msg string Message to log.
/// @example
/// nigiri.log.error("failed to connect to API")
#[lua_fn]
fn error(_lua: &Lua, #[ctx] plugin: Arc<str>, msg: String) -> mlua::Result<()> {
    tracing::error!(plugin = %plugin, "{msg}");
    Ok(())
}

lua_table! {
    /// Structured logging for plugins.
    ///
    /// Each call emits a tracing event tagged with the calling plugin's name.
    /// Messages show up in nigiri's log output, which you can view with `nigiri --log`.
    ///
    /// ```lua
    /// nigiri.log.info("ready")
    /// nigiri.log.warn("something looks off")
    /// ```
    "nigiri.log" => pub(crate) fn create_log_table(plugin: Arc<str>), DOCS [
        debug(plugin), info(plugin), warn(plugin), error(plugin),
    ]
}
