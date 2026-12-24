//! `register_script_tool`: long-lived NDJSON script plugins.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mlua::{Lua, Result as LuaResult, Table, Value as LuaValue};
use nigiri_lua_macro::{lua_fn, lua_table};
use nigiri_script::{
    MAX_SCRIPT_NAME_LEN, NIGIRI_ENV_PREFIX, ScriptSpec, is_valid_env_name, is_valid_script_name,
};

use crate::api::tool::parse_timeout_value;
use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::plugin_permissions::{Permission, PluginReach, require};

const SCRIPT_SPEC_FIELDS: &[&str] = &[
    "name",
    "command",
    "args",
    "cwd",
    "env",
    "timeout",
    "startup_timeout",
];
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT_PARSE_ERR: &str =
    "register_script_tool: 'timeout' must be a positive number, 0, or false";
const STARTUP_TIMEOUT_PARSE_ERR: &str =
    "register_script_tool: 'startup_timeout' must be a positive integer";
const ARGS_ERR: &str = "register_script_tool: 'args' must be an array of strings";
const ENV_ERR: &str = "register_script_tool: 'env' must be a table of string values";
const LOAD_ONLY_ERR: &str =
    "register_script_tool: script tools can only be registered while the plugin is loading";

#[derive(Clone, Default)]
pub(crate) struct PendingScripts {
    inner: Arc<Mutex<PendingScriptsInner>>,
}

#[derive(Default)]
struct PendingScriptsInner {
    loading: bool,
    specs: Vec<ScriptSpec>,
}

impl PendingScripts {
    pub(crate) fn begin_load(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loading = true;
    }

    pub(crate) fn drain(&self) -> Vec<ScriptSpec> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.loading = false;
        std::mem::take(&mut inner.specs)
    }

    pub(crate) fn discard(&self) {
        self.drain();
    }

    fn push(&self, spec: ScriptSpec) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.loading {
            return false;
        }
        inner.specs.push(spec);
        true
    }
}

fn string_field(spec: &Table, key: &str) -> LuaResult<Option<String>> {
    match spec.opt::<LuaValue>(key)? {
        None => Ok(None),
        Some(LuaValue::String(value)) => Ok(Some(value.to_str()?.to_owned())),
        Some(other) => Err(mlua::Error::runtime(format!(
            "register_script_tool: '{key}' must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn expand_string(value: &str, what: &str) -> LuaResult<String> {
    nigiri_storage::paths::expand_tilde(Path::new(value))
        .into_os_string()
        .into_string()
        .map_err(|_| {
            mlua::Error::runtime(format!(
                "register_script_tool: {what} is not valid UTF-8 after expanding '~'"
            ))
        })
}

fn parse_name(spec: &Table) -> LuaResult<String> {
    let name = string_field(spec, "name")?
        .ok_or_else(|| mlua::Error::runtime("register_script_tool: missing 'name'"))?;
    if !is_valid_script_name(&name) {
        return Err(mlua::Error::runtime(format!(
            "register_script_tool: invalid name '{name}' (must match [A-Za-z0-9_.-]+, at most {MAX_SCRIPT_NAME_LEN} characters)"
        )));
    }
    Ok(name)
}

fn parse_command(spec: &Table) -> LuaResult<String> {
    let command = string_field(spec, "command")?
        .ok_or_else(|| mlua::Error::runtime("register_script_tool: missing 'command'"))?;
    if command.trim().is_empty() {
        return Err(mlua::Error::runtime(
            "register_script_tool: 'command' must be non-empty",
        ));
    }
    expand_string(&command, "'command'")
}

fn parse_args(spec: &Table) -> LuaResult<Vec<String>> {
    let Some(value) = spec.opt::<LuaValue>("args")? else {
        return Ok(Vec::new());
    };
    let LuaValue::Table(table) = value else {
        return Err(mlua::Error::runtime(ARGS_ERR));
    };
    let mut args = Vec::new();
    for item in table.sequence_values::<LuaValue>() {
        let item = item.map_err(|_| mlua::Error::runtime(ARGS_ERR))?;
        let LuaValue::String(text) = item else {
            return Err(mlua::Error::runtime(ARGS_ERR));
        };
        let text = text.to_str().map_err(|_| mlua::Error::runtime(ARGS_ERR))?;
        args.push(expand_string(&text, "an arg")?);
    }
    Ok(args)
}

fn parse_cwd(spec: &Table) -> LuaResult<Option<PathBuf>> {
    match string_field(spec, "cwd")? {
        Some(cwd) => Ok(Some(PathBuf::from(expand_string(&cwd, "'cwd'")?))),
        None => Ok(None),
    }
}

fn parse_env(spec: &Table) -> LuaResult<Vec<(String, String)>> {
    let Some(value) = spec.opt::<LuaValue>("env")? else {
        return Ok(Vec::new());
    };
    let LuaValue::Table(table) = value else {
        return Err(mlua::Error::runtime(ENV_ERR));
    };
    let mut env = Vec::new();
    for pair in table.pairs::<LuaValue, LuaValue>() {
        let (key, value) = pair.map_err(|_| mlua::Error::runtime(ENV_ERR))?;
        let LuaValue::String(key) = key else {
            return Err(mlua::Error::runtime(
                "register_script_tool: 'env' keys must be strings",
            ));
        };
        let key = key.to_str()?.to_owned();
        if key.starts_with(NIGIRI_ENV_PREFIX) {
            return Err(mlua::Error::runtime(format!(
                "register_script_tool: env key '{key}' must not start with '{NIGIRI_ENV_PREFIX}'; nigiri sets those itself"
            )));
        }
        if !is_valid_env_name(&key) {
            return Err(mlua::Error::runtime(format!(
                "register_script_tool: invalid env key '{key}' (must match [A-Za-z_][A-Za-z0-9_]*)"
            )));
        }
        let LuaValue::String(value) = value else {
            return Err(mlua::Error::runtime(format!(
                "register_script_tool: env value for '{key}' must be a string"
            )));
        };
        env.push((key, value.to_str()?.to_owned()));
    }
    env.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(env)
}

fn parse_script_timeout(spec: &Table) -> LuaResult<Option<Duration>> {
    let Some(value) = spec.opt::<LuaValue>("timeout")? else {
        return Ok(Some(DEFAULT_TIMEOUT));
    };
    parse_timeout_value(value).map_err(|()| mlua::Error::runtime(TIMEOUT_PARSE_ERR))
}

fn parse_startup_timeout(spec: &Table) -> LuaResult<Duration> {
    let Some(value) = spec.opt::<LuaValue>("startup_timeout")? else {
        return Ok(DEFAULT_STARTUP_TIMEOUT);
    };
    let secs = match value {
        LuaValue::Integer(n) if n > 0 => n as u64,
        LuaValue::Number(n) if n > 0.0 && n.is_finite() && n.fract() == 0.0 => n as u64,
        _ => return Err(mlua::Error::runtime(STARTUP_TIMEOUT_PARSE_ERR)),
    };
    Ok(Duration::from_secs(secs))
}

/// Register a long-lived script plugin that offers tools over a small NDJSON
/// protocol on stdin and stdout, one UTF-8 JSON object per line. Unlike a
/// script the model can write, this process stays alive across calls: declare
/// its tools once in `register_script_tool`, then call them like any native
/// tool.
///
/// Each registered script is one child process. It is started when the plugin
/// finishes loading and stopped when the plugin is unloaded, reloaded, or
/// replaced. A process that exits or crashes is not restarted until
/// `/reload`; calls to its tools fail with an error naming the script and tool.
/// A script that fails to start or fails the handshake does not fail the Lua
/// plugin: it is recorded as a failed script entry and the plugin's Lua tools
/// still load.
///
/// Wire protocol (protocol version 1): nigiri writes requests such as
/// `{"id":1,"method":"tools/list","params":{}}`, `{"id":2,"method":"tools/call",
/// "params":{"name":"search","input":{...},"context":{"session_id":...,
/// "tool_use_id":...}}}`, and `{"id":3,"method":"run","params":{"input":{},"context":
/// {"session_id":null,"tool_use_id":null}}}`. The script answers each request
/// on stdout with the same `id`, either `{"id":N,"result":...}` or
/// `{"id":N,"error":"message"}`. Logs go to stderr; stdout carries protocol
/// only.
///
/// The `tools/list` handshake result has `{"protocol":1,"tools":[{"name":
/// "search","description":"...","schema":{...},"kind":"execute"}]}`. Tool
/// names must match `[A-Za-z_][A-Za-z0-9_]*`, have a non-empty description,
/// and a JSON Schema object accepted by the tool schema validator. A
/// `tools/call` result is either a string or `{"output":"...",
/// "is_error":false}`. An `error` line becomes a tool error. The optional
/// `run` method, used by `/plugin`, takes the same result shapes and an
/// `error` line shows as its run failure.
///
/// Registering a script takes the `run` permission: add `run = true` under
/// `[permissions]` in the plugin's `plugin.toml`. Every script tool declares
/// `run` to the model and prompts for permission on each call with the
/// script's command line as the scope; there is no `skip_permission` switch.
/// A plugin that holds `run` can pre-approve calls with
/// `nigiri.api.register_permission_rule`.
///
/// @param spec table Script specification:
///   name            (string)   Required. Script name, unique across the host:
///                              `[A-Za-z0-9_.-]+`, at most 64 characters.
///                              Shown in `/plugin` and permission errors.
///   command         (string)   Required. Executable to spawn directly (no
///                              shell). A leading `~` is expanded.
///   args            (string[]) Optional. Arguments passed to `command`. A
///                              leading `~` in each argument is expanded.
///   cwd             (string)   Optional. Working directory; a leading `~` is
///                              expanded. Defaults to nigiri's current
///                              directory when the script is spawned.
///   env             (table)    Optional. Extra environment variables as
///                              `{ NAME = "value" }`. Keys must match
///                              `[A-Za-z_][A-Za-z0-9_]*` and must not start
///                              with `NIGIRI_`; values are passed verbatim.
///                              Nigiri sets `NIGIRI_SCRIPT_NAME`,
///                              `NIGIRI_VERSION`, and `NIGIRI_PROJECT_DIR`.
///   timeout         (number)   Optional per-call timeout in seconds. Default:
///                              60. `0` or `false` disables the per-call
///                              timeout; the caller's deadline still applies.
///   startup_timeout (number)   Optional handshake timeout in seconds.
///                              Default: 10. Must be a positive integer.
/// @return
/// @example
/// nigiri.api.register_script_tool({
///   name = "notes",
///   command = "python3",
///   args = { "~/scripts/notes.py" },
///   timeout = 30,
/// })
///
/// -- The script answers tools/list with:
/// -- {"id":1,"result":{"protocol":1,"tools":[{
/// --   "name":"search","description":"Search notes",
/// --   "schema":{"type":"object","properties":{"q":{"type":"string"}}}
/// -- }]}}
#[lua_fn]
async fn register_script_tool(
    lua: Lua,
    #[ctx] pending: PendingScripts,
    #[ctx] reach: PluginReach,
    spec: Table,
) -> LuaResult<()> {
    require(&lua, reach.permissions(), Permission::Run)?;
    reject_unknown_fields(&spec, SCRIPT_SPEC_FIELDS, "register_script_tool")?;
    let name = parse_name(&spec)?;
    let command = parse_command(&spec)?;
    let args = parse_args(&spec)?;
    let cwd = parse_cwd(&spec)?;
    let env = parse_env(&spec)?;
    let timeout = parse_script_timeout(&spec)?;
    let startup_timeout = parse_startup_timeout(&spec)?;
    if !pending.push(ScriptSpec {
        name: Arc::from(name),
        command,
        args,
        cwd,
        env,
        timeout,
        startup_timeout,
    }) {
        return Err(mlua::Error::runtime(LOAD_ONLY_ERR));
    }
    Ok(())
}

lua_table! {
    /// Script plugins: start a language-agnostic child process that declares
    /// tools over NDJSON. See `register_script_tool` for the protocol and
    /// permissions.
    extend "nigiri.api" => pub(crate) fn add_script_methods(pending: PendingScripts, reach: PluginReach), DOCS [
        register_script_tool(pending, reach),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mlua::Lua;
    use nigiri_script::ScriptSpec;
    use test_case::test_case;

    use super::PendingScripts;
    use crate::api::script::LOAD_ONLY_ERR;
    use crate::plugin_permissions::{
        MANIFEST_FILE, PERMISSION_DENIED, Permission, PluginPermissions, PluginReach,
    };

    const TEST_PLUGIN: &str = "script_test";
    const MINIMAL_SPEC: &str = r#"{ name = "notes", command = "sh" }"#;
    const DEFAULT_TIMEOUT_SECS: u64 = 60;
    const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 10;
    const RUN_ERR_PREFIX: &str = "register_script_tool:";

    fn setup(permissions: PluginPermissions) -> (Lua, PendingScripts) {
        let lua = Lua::new();
        let pending = PendingScripts::default();
        let reach = PluginReach::new(permissions).owned_by(Arc::from(TEST_PLUGIN));
        let api = lua.create_table().unwrap();
        super::add_script_methods(&api, &lua, pending.clone(), reach).unwrap();
        lua.globals().set("api", api).unwrap();
        (lua, pending)
    }

    async fn register_with(
        permissions: PluginPermissions,
        spec: &str,
    ) -> mlua::Result<Vec<ScriptSpec>> {
        let (lua, pending) = setup(permissions);
        pending.begin_load();
        lua.load(format!("return api.register_script_tool({spec})"))
            .eval_async::<()>()
            .await?;
        Ok(pending.drain())
    }

    async fn register(spec: &str) -> Vec<ScriptSpec> {
        register_with(PluginPermissions::trusted(), spec)
            .await
            .unwrap_or_else(|e| panic!("expected spec to register: {e}"))
    }

    async fn register_err(spec: &str) -> String {
        register_with(PluginPermissions::trusted(), spec)
            .await
            .expect_err("expected spec to be rejected")
            .to_string()
    }

    #[tokio::test]
    async fn minimal_spec_uses_defaults() {
        let specs = register(MINIMAL_SPEC).await;
        assert_eq!(specs.len(), 1);
        let spec = &specs[0];
        assert_eq!(spec.name.as_ref(), "notes");
        assert_eq!(spec.command, "sh");
        assert!(spec.args.is_empty());
        assert_eq!(spec.cwd, None);
        assert!(spec.env.is_empty());
        assert_eq!(
            spec.timeout,
            Some(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        );
        assert_eq!(
            spec.startup_timeout,
            Duration::from_secs(DEFAULT_STARTUP_TIMEOUT_SECS)
        );
    }

    #[tokio::test]
    async fn all_fields_are_parsed() {
        let specs = register(
            r#"{
                name = "notes_2.0-a",
                command = "python3",
                args = { "-u", "script.py" },
                cwd = "/tmp",
                env = { ZED = "~/keep", ALPHA = "1" },
                timeout = 5,
                startup_timeout = 3,
            }"#,
        )
        .await;
        let spec = &specs[0];
        assert_eq!(spec.name.as_ref(), "notes_2.0-a");
        assert_eq!(spec.command, "python3");
        assert_eq!(spec.args, vec!["-u", "script.py"]);
        assert_eq!(spec.cwd, Some(std::path::PathBuf::from("/tmp")));
        assert_eq!(
            spec.env,
            vec![
                ("ALPHA".to_owned(), "1".to_owned()),
                ("ZED".to_owned(), "~/keep".to_owned()),
            ],
            "env values are passed verbatim, not tilde-expanded"
        );
        assert_eq!(spec.timeout, Some(Duration::from_secs(5)));
        assert_eq!(spec.startup_timeout, Duration::from_secs(3));
    }

    #[test_case("0" ; "zero")]
    #[test_case("false" ; "false")]
    #[tokio::test]
    async fn timeout_zero_or_false_disables_the_per_call_timeout(value: &str) {
        let specs = register(&format!(
            r#"{{ name = "notes", command = "sh", timeout = {value} }}"#
        ))
        .await;
        assert_eq!(specs[0].timeout, None);
    }

    #[tokio::test]
    async fn fractional_timeout_preserves_seconds() {
        let specs = register(r#"{ name = "notes", command = "sh", timeout = 0.5 }"#).await;
        assert_eq!(specs[0].timeout, Some(Duration::from_millis(500)));
    }

    #[tokio::test]
    async fn registration_outside_a_load_is_rejected() {
        let (lua, _pending) = setup(PluginPermissions::trusted());
        let err = lua
            .load(format!("return api.register_script_tool({MINIMAL_SPEC})"))
            .eval_async::<()>()
            .await
            .expect_err("registering after the load must fail")
            .to_string();
        assert!(err.contains(LOAD_ONLY_ERR), "got: {err}");
    }

    #[tokio::test]
    async fn missing_run_permission_denies_registration() {
        let err = register_with(PluginPermissions::denied(), MINIMAL_SPEC)
            .await
            .expect_err("a plugin without run must not register a script")
            .to_string();
        assert!(err.contains(PERMISSION_DENIED), "got: {err}");
        assert!(err.contains(Permission::Run.manifest_key()), "got: {err}");
        assert!(err.contains(MANIFEST_FILE), "got: {err}");
    }

    #[tokio::test]
    async fn missing_run_permission_wins_over_an_invalid_spec() {
        let err = register_with(
            PluginPermissions::denied(),
            r#"{ name = "bad name!", command = "" }"#,
        )
        .await
        .expect_err("permission is checked before the spec")
        .to_string();
        assert!(err.contains(PERMISSION_DENIED), "got: {err}");
    }

    #[test_case(r#"{ command = "sh" }"#, "missing 'name'" ; "missing_name")]
    #[test_case(r#"{ name = "", command = "sh" }"#, "invalid name" ; "empty_name")]
    #[test_case(r#"{ name = "bad name!", command = "sh" }"#, "invalid name" ; "invalid_name_chars")]
    #[test_case(r#"{ name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", command = "sh" }"#, "invalid name" ; "name_too_long")]
    #[test_case(r#"{ name = 42, command = "sh" }"#, "'name' must be a string" ; "name_wrong_type")]
    #[test_case(r#"{ name = "notes" }"#, "missing 'command'" ; "missing_command")]
    #[test_case(r#"{ name = "notes", command = "" }"#, "'command' must be non-empty" ; "empty_command")]
    #[test_case(r#"{ name = "notes", command = "   " }"#, "'command' must be non-empty" ; "blank_command")]
    #[test_case(r#"{ name = "notes", command = 42 }"#, "'command' must be a string" ; "command_wrong_type")]
    #[test_case(r#"{ name = "notes", command = "sh", args = "--flag" }"#, "'args' must be an array of strings" ; "args_wrong_type")]
    #[test_case(r#"{ name = "notes", command = "sh", args = { "ok", 42 } }"#, "'args' must be an array of strings" ; "arg_not_string")]
    #[test_case(r#"{ name = "notes", command = "sh", cwd = 42 }"#, "'cwd' must be a string" ; "cwd_wrong_type")]
    #[test_case(r#"{ name = "notes", command = "sh", env = "FOO=1" }"#, "'env' must be a table of string values" ; "env_wrong_type")]
    #[test_case(r#"{ name = "notes", command = "sh", env = { FOO = 42 } }"#, "env value for 'FOO' must be a string" ; "env_value_not_string")]
    #[test_case(r#"{ name = "notes", command = "sh", env = { ["1BAD"] = "x" } }"#, "invalid env key" ; "env_key_invalid")]
    #[test_case(r#"{ name = "notes", command = "sh", env = { ["BAD-KEY"] = "x" } }"#, "invalid env key" ; "env_key_hyphen")]
    #[test_case(r#"{ name = "notes", command = "sh", env = { NIGIRI_VERSION = "x" } }"#, "must not start with 'NIGIRI_'" ; "env_key_nigiri_prefix")]
    #[test_case(r#"{ name = "notes", command = "sh", timeout = -1 }"#, "'timeout' must be a positive number" ; "negative_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", timeout = true }"#, "'timeout' must be a positive number" ; "true_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", timeout = "5" }"#, "'timeout' must be a positive number" ; "string_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", startup_timeout = 0 }"#, "'startup_timeout' must be a positive integer" ; "zero_startup_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", startup_timeout = -2 }"#, "'startup_timeout' must be a positive integer" ; "negative_startup_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", startup_timeout = false }"#, "'startup_timeout' must be a positive integer" ; "false_startup_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", startup_timeout = 1.5 }"#, "'startup_timeout' must be a positive integer" ; "fractional_startup_timeout")]
    #[test_case(r#"{ name = "notes", command = "sh", bogus = 1 }"#, "unknown field" ; "unknown_field")]
    #[tokio::test]
    async fn spec_validation_rejects(spec: &str, expected: &str) {
        let err = register_err(spec).await;
        assert!(
            err.contains(RUN_ERR_PREFIX) && err.contains(expected),
            "expected `{expected}` in: {err}"
        );
    }
}
