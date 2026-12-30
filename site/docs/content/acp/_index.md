+++
title = "ACP"
weight = 22
[extra]
group = "Guides"
+++

# ACP (Agent Client Protocol)

Run Nigiri inside your editor. `nigiri acp` starts an [ACP](https://agentclientprotocol.com/) server over stdio, so any ACP-capable editor (like [Zed](https://zed.dev/)) can drive Nigiri as its coding agent.

```bash
nigiri acp
```

## Zed setup

Add Nigiri as a custom agent in Zed's `settings.json`:

```json
"agent_servers": {
  "Nigiri": {
    "default_config_options": {
      "model": "deepseek/deepseek-flash"
    },
    "type": "custom",
    "command": "nigiri",
    "args": ["acp"],
    "env": {}
  }
}
```

The `model` value is a `provider/model-id` spec, same format as `nigiri --model`.

## Flags

```bash
nigiri acp -m anthropic/claude-sonnet-4-6
nigiri acp --yolo
nigiri --no-jit acp
```

`nigiri acp` takes only `-m` / `--model` and `--yolo`. Global flags go before the subcommand: `nigiri --no-jit acp`, not `nigiri acp --no-jit`. `--allowed-tools` and `--disallowed-tools` apply to every session: `nigiri --allowed-tools read,grep acp`.

## What works

- **Sessions persist.** Loading a session replays the full conversation in the editor.
- **Resume picker.** The editor can list this project's stored sessions, newest first.
- **Model switching.** Pick any configured model from the editor's dropdown, mid-session. Providers that fetch their model list (like OpenRouter) fill in a few moments after the session starts.
- **Modes.** Switch between build (full access) and plan (plan-file writes only). Plan files live in the state directory as in the TUI (`…/plans/<slug>.md`), not in the SDK's `./plan.md`.
- **Permissions.** Tool permission prompts appear in the editor: allow or reject, once or always.
- **Questions.** The `question` tool becomes a native form in the editor (ACP elicitation). Without elicitation support the tool is dropped, and the model asks in plain text.
- **Live tool calls.** Tool progress streams as it happens, including subagents and batched calls.
- **Images and context.** Prompts can include images and editor-attached files.

Authentication, providers, and permissions come from your normal Nigiri config, so set up [providers](/docs/providers/) first.

The editor picks each session's working directory, and that folder's own
[trust](/docs/folder-trust/) decides whether its `.nigiri` config loads. ACP never
asks, so trust a project with `nigiri trust add` in it, match it with a
`trust.paths` pattern, or start the server with `nigiri --trust acp`.

## Sessions

One `nigiri acp` process serves many sessions. Zed opens each agent thread as its own session, with its own cwd, model, mode, and history.

Sessions in the folder you launched `nigiri acp` from run in that process. Each other folder, subfolders included, gets one child `nigiri acp` that serves all of its sessions. So every project loads its own plugins, config, `.env`, and `AGENTS.md`:

```
editor ── nigiri acp (~/code/app)             sessions in ~/code/app
              ├── nigiri acp (~/code/lib)     sessions in ~/code/lib
              └── nigiri acp (~/code/app/web) sessions in ~/code/app/web
```

Children get the same flags and log to the same stderr. They start without the variables from the launch folder's `.env`. If a child fails to start, for example on a broken `init.lua`, the editor shows the last lines of its error.

- `session/cancel` cancels the running or queued prompt, which answers `cancelled`.
- `session/close` ends one session, cancels its prompt, and drops anything queued. Its `SessionEnd` hook can run while the last run is still winding down.
- Loading a session that is already open reloads only that session.
- End of input closes every session. SIGINT and SIGTERM do the same, then exit with 130 or 143.
- A compaction a plugin asks for with [`nigiri.session.request_compact`](/docs/lua-api/#nigiri-session-request_compact) sends the editor no text. Its cost counts toward the session, and a failure shows as a notice. `session/cancel` ends it, and a prompt sent meanwhile waits for it.

Each session starts its own [MCP](/docs/mcp/) servers: the ones configured for its cwd, plus any the editor sends. Two threads in the same project run two copies of each server.

## Commands

Type `/` in the editor's prompt to see the commands for the session:

- `/compact`, with optional guidance for the summary.
- [Custom commands](/docs/commands/#custom-commands) found for the session's cwd. `nigiri --no-commands acp` leaves them out.
- [MCP prompts](/docs/mcp/#prompts) of the session's servers, listed once the servers connect.

A command must start the prompt. Text, files, and images after it go along with it, except for `/compact`, which drops them. An MCP prompt missing a required argument replies with its usage instead of reaching the model.

The editor's own controls replace TUI-only commands like `/model`. Lua plugin commands are not available over ACP yet.

## Background tasks

`background = true` and `background_on_timeout` move work to the background as in the TUI. No turn starts on its own, so results arrive with the next prompt. Closing the session stops the work.

Moves are on by default. `nigiri --background-timeout 0 acp` turns them off, and other values change nothing in ACP. See [Background Tasks](/docs/background-tasks/#headless-sdk-and-acp).
