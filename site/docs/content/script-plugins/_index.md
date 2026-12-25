+++
title = "Script Plugins"
weight = 26
[extra]
group = "Guides"
+++

# Script plugins

A script plugin is a long-lived external process that offers tools to the model
in any language. Nigiri starts the process when its Lua plugin finishes loading
and talks to it over NDJSON on stdin and stdout. The Python plugin engine is
separate and unchanged. See [Plugins](/docs/plugins/) for Lua plugins.

## Register a script

Call `nigiri.api.register_script_tool` from `init.lua` or any Lua plugin:

```lua
nigiri.api.register_script_tool({
  name = "notes",
  command = "python3",
  args = { "~/.config/nigiri/scripts/notes.py" },
  timeout = 30,
})
```

The spec fields:

| Field | Type | Default | Meaning |
|-------|------|---------|---------|
| `name` | string | required | Script name, unique across the host. `[A-Za-z0-9_.-]+`, at most 64 characters. Shown in `/plugin` and errors |
| `command` | string | required | Executable to spawn directly. No shell parses this command. A leading `~` is expanded |
| `args` | string[] | none | Arguments for `command`. A leading `~` in each argument is expanded |
| `cwd` | string | current directory | Working directory of the process. A leading `~` is expanded |
| `env` | table | none | Extra environment variables as `{ NAME = "value" }`. Keys match `[A-Za-z_][A-Za-z0-9_]*` and cannot start with `NIGIRI_` |
| `timeout` | number | `60` | Per-call timeout in seconds. `0` or `false` disables it, while the caller deadline still applies |
| `startup_timeout` | number | `10` | Handshake timeout in seconds. Must be a positive integer |

Several scripts can be registered, including several from one Lua plugin. One
script can declare several tools.

The process inherits the environment without provider API keys: built-in
providers, providers configured in `providers.toml`, and providers from the
models.dev catalog. Nigiri reads catalog keys from the loaded catalog or its
cache on disk, so a script started before the catalog loads still loses them.
A fresh install has no cached catalog to read, so only the built-in and
configured provider keys are stripped until the first fetch.

Credentials shared with other CLIs stay: `GITHUB_TOKEN`, `GH_TOKEN`, `HF_TOKEN`,
`DIGITALOCEAN_ACCESS_TOKEN`, `DATABRICKS_HOST`, `DATABRICKS_TOKEN`,
`CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_API_KEY`, `SNOWFLAKE_ACCOUNT`,
`WANDB_API_KEY`, and `VULTR_API_KEY`. The process also gets the spec `env` and
these variables:

| Variable | Value |
|----------|-------|
| `NIGIRI_SCRIPT_NAME` | The registered script name |
| `NIGIRI_VERSION` | The running nigiri version |
| `NIGIRI_PROJECT_DIR` | The working directory used to start the process |

## Wire protocol

Protocol version 1 uses one UTF-8 JSON object per line. Nigiri writes requests
to stdin. The script writes responses to stdout and logs to stderr. Stdout must
carry protocol lines only. Lines over 8 MiB are rejected.

Requests carry an increasing positive integer `id`:

```json
{"id":1,"method":"tools/list","params":{}}
{"id":2,"method":"tools/call","params":{"name":"search_notes","input":{"query":"meeting"},"context":{"session_id":"...","tool_use_id":"..."}}}
{"id":3,"method":"run","params":{"input":{},"context":{"session_id":null,"tool_use_id":null}}}
```

Every response echoes the request `id` with either `result` or `error`:

```json
{"id":1,"result":{"protocol":1,"tools":[{"name":"search_notes","description":"Search notes","schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}]}}
{"id":2,"result":"no matching notes"}
{"id":2,"result":{"output":"no matching notes","is_error":false}}
{"id":2,"error":"index is unavailable"}
```

Rules:

- `tools/list` is the handshake. `result.protocol` must be `1` and `result.tools`
  must be an array of tool definitions.
- A tool definition needs `name`, `description`, and `schema`. `kind` is
  optional. Names match `[A-Za-z_][A-Za-z0-9_]*` and are at most 64 characters.
  Descriptions must be non-empty. The schema is the same JSON Schema form used
  by `register_tool`.
- A `tools/call` result is a string or an object with a string `output` and an
  optional boolean `is_error`. Any other shape fails the call. An `error`
  response also fails the call.
- `run` is optional. `/plugin` calls it with empty input and null context.
  It accepts the same result shapes as `tools/call`. A script without a run
  action replies with an `error`, which `/plugin` shows as the run failure.
- `tools/call` and `run` can arrive concurrently. Match responses by `id`. A
  script that handles requests one at a time is still valid.
- `context` carries `session_id` and `tool_use_id` when present, otherwise
  null. Stderr lines are logged with the script name.

## Example script

A minimal Python script that declares one tool and implements `run`:

```python
import json
import sys


def reply(request_id, body):
    sys.stdout.write(json.dumps({"id": request_id, **body}) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    request = json.loads(line)
    request_id = request["id"]
    method = request["method"]

    if method == "tools/list":
        reply(request_id, {"result": {"protocol": 1, "tools": [{
            "name": "search_notes",
            "description": "Search notes for a query",
            "schema": {
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
            },
        }]}})
    elif method == "tools/call":
        query = request["params"]["input"]["query"]
        reply(request_id, {"result": f"no matching notes for {query}"})
    elif method == "run":
        reply(request_id, {"result": "notes script is ready"})
    else:
        reply(request_id, {"error": f"unknown method {method}"})
```

Launch it with `command = "python3"` and `args = { "~/.config/nigiri/scripts/notes.py" }`.

## Permissions

Registering a script needs the `run` permission for the Lua plugin that calls
`register_script_tool`. Add this to the `plugin.toml` next to the Lua file. For
`~/.config/nigiri/init.lua` that file is `~/.config/nigiri/plugin.toml`. A
missing `plugin.toml` denies every permission, so create it even for the `run`
grant.

```toml
[permissions]
run = true
```

Every script tool declares the `run` permission to the model. Each call goes
through the permission manager and prompts with the script command line as its
single scope. There is no way for a script tool to skip this prompt. A Lua
plugin that holds `run` can pre-approve calls with
[`nigiri.api.register_permission_rule`](/docs/lua-api/#nigiri-api-register_permission_rule),
or you can add allow rules in your permission configuration.

## Lifecycle and errors

- Nigiri starts each script when its Lua plugin loads and completes the
  `tools/list` handshake within `startup_timeout`.
- Script processes stop when the Lua plugin is unloaded, reloaded, or replaced,
  and when the TUI exits.
- A crashed or exited script is not restarted automatically. Calls to its tools
  fail with an error until `/reload` loads the plugin again.
- A script that fails to start or fails the handshake does not fail the Lua
  plugin. It is recorded as an error, other tools from the plugin still load,
  startup prints a warning, and `/plugin` shows the script entry with the error.
- Tool names must be unique across Lua, script, and native tools. A conflicting
  script fails with an error while the rest of the Lua plugin keeps its tools.
- Tool results are trimmed to the configured tool output limits. A timed-out or
  cancelled call returns an error and removes its pending request. It does not
  stop the script process.
- The script's working directory is fixed when it starts. Changing the project
  directory later does not move the process.

## `/plugin`

`/plugin` lists Python plugins and script plugins together. Each entry shows
its language and tool count, or its load error. Selecting a script entry calls
its `run` method with empty input and shows the returned text in chat. A failure
or an unsupported run method appears as a plugin error.
