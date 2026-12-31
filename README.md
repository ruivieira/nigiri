<p align="center">
  <img src="./nigiri.png" alt="nigiri logo" width="320">
</p>

# nigiri

> **Note:** This project is a fork of the [maki](https://github.com/tontinton/maki) project. Most features come from maki; [Nigiri additions](#nigiri-additions) are listed below.

An AI coding agent optimized for minimal use of context tokens, while providing a great user experience.

I got frustrated with existing coding agents and hitting hourly/weekly token limits, so I built nigiri. It's a single Rust binary with a TUI, a bunch of tricks to keep junk out of the context window, and a Neovim style Lua plugin system.

```sh
curl -fsSL https://raw.githubusercontent.com/ruivieira/nigiri/refs/heads/main/install.sh | sh
```

Other platforms and ways to install are [below](#installation).

## Nigiri additions

### Memory

Durable facts live in SQLite as [`event-memory`](https://github.com/ruivieira/event-memory) `fact` views ([crates.io](https://crates.io/crates/event-memory)), replacing the upstream markdown-note store and importing existing notes once on first use.

* Project and user scopes with slug ids, per-scope character budgets, and a session-start prompt block rendered with `BudgetedRenderer` and frozen for the session.
* FTS5 bm25 search with a substring fallback.
* A `memory` tool with `list`, `search`, `add`, `update` and `delete`; `/memory` to view and delete facts; `nigiri.memory` Lua API; `nigiri memory` CLI (`list`, `show`, `search`, `delete`, `reset`).
* Opt-in `memory.review` background pass on the weak model tier, and `memory.*` config settings.

See the [memory documentation](https://ruivieira.dev/nigiri/docs/memory.html), the [memory design post](https://ruivieira.dev/blog/2026-12-24.html) and the [Agent memory research](https://ruivieira.dev/ai/memory.html).

### Skill routing

Skill catalogues are rendered and searched by [`skill-engine`](https://github.com/ruivieira/skill-engine) ([crates.io](https://crates.io/crates/skill-engine)). The default `catalog` preset keeps the original `<available_skills>` prefix. `on_demand` replaces descriptions with one line per skill and ranks skills with BM25F and a trigram fallback, and `lexical` clips descriptions to a character budget. Set `plugins.skill.router` in `init.lua` to switch preset; `on_demand` and `lexical` add an optional `query` field to the `skill` tool. Skill discovery is recursive, and the `nigiri.skills` Lua API exposes rendering, search and presets, with `skill.catalog`, `skill.render` and `skill.select` slots for plugins. See the [skills documentation](https://ruivieira.dev/nigiri/docs/skills.html) and [Skill routing and delegation](https://ruivieira.dev/ai/skill-engine.html).

### Lua API

#### Database

Lua plugins open SQLite databases through `nigiri.db`: file or `":memory:"` databases, single-statement `select`, `update`, `delete`, `execute` and `close` with positional parameters. File handles can be read-only, and calls are gated by `fs_read` and `fs_write`. See the [database documentation](https://ruivieira.dev/nigiri/docs/database.html) and the [Lua API reference](https://ruivieira.dev/nigiri/docs/lua-api.html#nigiri-db).

#### TOON

Lua plugins convert JSON to [TOON](https://github.com/toon-format/spec/blob/main/SPEC.md), a compact format for structured data with fewer tokens, with `nigiri.json.to_toon(json_string)` returning a `(toon, err)` pair. Invalid JSON reports an error instead of throwing. See the [TOON documentation](https://ruivieira.dev/nigiri/docs/toon.html).

#### Kubernetes

Lua plugins read and change Kubernetes resources through `nigiri.k8s`, built on the `kube` client. A client comes from a kubeconfig (`KUBECONFIG`, `~/.kube/config` or an explicit path) or from in-cluster config, and resource methods take generic descriptors for any group, version and kind. `get`, `list`, `create`, `replace`, `patch`, `apply`, `delete`, `watch` and pod `logs` cover reading, writing, watching and streaming. Every call needs the `k8s` plugin permission, which also covers exec credential plugins configured in the kubeconfig. See the [Kubernetes documentation](https://ruivieira.dev/nigiri/docs/kubernetes.html) and the [Lua API reference](https://ruivieira.dev/nigiri/docs/lua-api.html#nigiri-k8s).

#### Process runner

`nigiri.fn.run(argv, opts)` runs a command from an argv list without a shell and waits for it to finish. It returns `{ ok, exit_code, stdout, stderr, truncated }`, plus `detail` on failure, or `nil` and an error when the process cannot start or times out. A shell string is rejected.

Options are `cwd` (tilde-expanded), `env`, `tail` (default 1024), `timeout_ms` (default 30000), `stdout` (a path requiring `fs_write`, or `false` to discard) and `scope`. A timed-out process is killed before the error is returned. When `scope` is omitted it uses the active task if one owns jobs, otherwise `"plugin"`, so helpers also work outside a task. See the [`nigiri.fn.run` API reference](https://ruivieira.dev/nigiri/docs/lua-api.html#nigiri-fn-run).

#### Temporary directories

`nigiri.fs.mkdtemp(parent, opts)` creates a uniquely named directory under `parent` atomically and returns its absolute path, or `nil` and an error. Two callers racing for the same name cannot both succeed. Options are `prefix` (default `"tmp-"`), `suffix` (both single filename fragments, with no path separators) and `parents` (create missing parent directories first). It requires `fs_write`. See the [`nigiri.fs.mkdtemp` API reference](https://ruivieira.dev/nigiri/docs/lua-api.html#nigiri-fs-mkdtemp).

#### Path resolution

`nigiri.fs.realpath(path)` resolves a path to its canonical absolute form, following symlinks and normalising `.` and `..` segments. It expands `~/`, requires the path to exist, and needs `fs_read`. Unlike `nigiri.fs.normalize`, which works on the string alone, it touches the filesystem. A missing path, unresolvable symlink or non-UTF-8 result returns `nil` and an error. See the [`nigiri.fs.realpath` API reference](https://ruivieira.dev/nigiri/docs/lua-api.html#nigiri-fs-realpath).

#### Todo

Lua plugins manage tasks in a Taskwarrior-compatible database through `nigiri.todo`: `add`, `list`, `get`, `modify`, `done`, `delete` and `undo` over a directory holding one `taskchampion.sqlite3`, the same format Taskwarrior 3 uses. The directory is created by the first write. Every function takes the database directory as its first argument, tasks are addressed by uuid, each mutating call is one undo step (`modify` with an empty changes table changes nothing and records no undo step), and calls are gated by `fs_read` and `fs_write`. See the [`nigiri.todo` API reference](https://ruivieira.dev/nigiri/docs/lua-api.html#nigiri-todo).

### Plugins and tools

Script plugins register tools for the model via `nigiri.api.register_script_tool`: a long-lived process speaking NDJSON over stdin and stdout, declaring schema'd tools and an optional `run` method. Registration and each call prompt for the `run` permission, provider API keys are stripped from the child environment, and the process stops when its Lua plugin unloads or the TUI exits (restart with `/reload`). See the [script plugins documentation](https://ruivieira.dev/nigiri/docs/script-plugins.html).

* `/plugin` lists installed script plugins with tool count or load error; selecting one calls its `run` handler.

### Smaller additions

* Recursive skill discovery: a `SKILL.md` at any depth under a skills root counts.
* The `blood` theme from the blood-lang.org palette, default on first run.
* Sushi splash logo and startup summary with `skills`, `plugins`, `tools` and `mcp` counts (`nigiri.api.set_stats`).
* Emoji prompt role labels: chopsticks for user messages and sushi for assistant messages.
* `/tools` lists every registered tool with its plugin, language, path, reach, audiences, parameters and enabled state, and opens a scrollable detail view. See the [commands documentation](https://ruivieira.dev/nigiri/docs/commands.html).

### Fork and docs

Repository links, docs, the site, install scripts, releases and `nigiri update` point at `ruivieira/nigiri`. The fork has its own logo, a CHANGELOG split into upstream (maki) and downstream (nigiri) sections, Linux-only CI and a `Makefile` (`build`, `run`, `install`, `clean`).

## Installation

```sh
# Linux / macOS / Git Bash on Windows
curl -fsSL https://raw.githubusercontent.com/ruivieira/nigiri/refs/heads/main/install.sh | sh

# Windows (PowerShell)
irm https://raw.githubusercontent.com/ruivieira/nigiri/refs/heads/main/install.ps1 | iex

# Nix
nix run github:ruivieira/nigiri

# Living on the edge (main branch)
cargo install --locked --git https://github.com/ruivieira/nigiri.git nigiri
```

Building from source needs a C/C++ toolchain and cmake, because wasmtime installs its C headers for tree-sitter.

Don't blindly trust shell scripts, download it first (`curl -fsSL https://raw.githubusercontent.com/ruivieira/nigiri/refs/heads/main/install.sh -o install.sh`, or `irm https://raw.githubusercontent.com/ruivieira/nigiri/refs/heads/main/install.ps1 -OutFile install.ps1`), read it, then run it.

The scripts install to `~/.local/bin`, or `%LOCALAPPDATA%\nigiri` on Windows (added to your user PATH). Override with `NIGIRI_INSTALL_DIR` / `$env:NIGIRI_INSTALL_DIR`.

Or download a pre-built binary from [GitHub Releases](https://github.com/ruivieira/nigiri/releases/latest).

Then set an API key for one of the [providers](#supported-providers) and run `nigiri` in your project. Config lives in `~/.config/nigiri/init.lua`.

Packaging nigiri? Build with `NIGIRI_DISABLE_UPDATE=1` to turn off self-update, see `nigiri update`.

## Features from maki

These are upstream features from [maki](https://github.com/tontinton/maki), synced from there.

### Context efficiency

The whole conversation is re-sent to the model on every turn, so anything that lands in context is paid for again and again until the session ends. Most of nigiri is about keeping stuff out.

* `index` tool - uses [tree-sitter](https://tree-sitter.github.io/tree-sitter) to parse supported programming languages into a high level skeleton of a file, with exact start-end lines of each item (e.g. a function's implementation is lines 150-165). Encouraged before reads. For my usage it adds 59 tok/turn but saves 224 tok/turn on read calls, saving 165 tok/turn.
* `code_execution` tool - uses [monty](https://github.com/pydantic/monty) to run an interpreter with all other tools available as async functions. Nigiri uses it to filter / summarize / transform / pipe data between tools without the intermediate output reaching the context window. MCP tools are callable from it too, and `open()` reads files through nigiri. Sandbox limited by time & memory.
* `task` tool - when delegating work to subagents, the AI chooses whether to run weak / medium / strong model of the used provider. Think haiku / sonnet / opus. The subagent burns its own context on greps and dead ends, only the summary comes back to yours.
* MCP tools are deferred behind a single `tool_search` tool. Datadog's MCP server alone has over 100 tools, and you don't want those definitions in every request when the model uses maybe two.
* Background tasks - press Ctrl-B on a slow build, test run or subagent, and the model gets a short receipt and keeps working. The result arrives as a message when it's done, so no turns are wasted on polling. The model can also start things in the background on its own.
* Interrupting isn't a waste. Press Escape on a long running tool and whatever it printed so far still goes to the model, marked as partial, so the next turn doesn't run it all again.
* Long bash output keeps both the start and the end, since errors and test summaries are usually at the end.
* System prompt, tool descriptions and tool examples are all concise, I've made sure not to bloat your context.
* Uses [rtk](https://github.com/rtk-ai/rtk) if installed, disable with `nigiri.setup({ agent = { rtk = false } })` in your `init.lua`. Saves ~50% of bash output tokens. Bash is 12% of total token usage, so 6% is nice, but using `index` on reads (65% of total) gave me more benefit. I think I'll do bash output filtering like this myself in a future release.

### User experience

* SUPER fast startup, 60 FPS and light on memory. No JavaScript, using [ratatui](https://ratatui.rs) for the TUI. Even the splash screen animation uses SIMD.
* Philosophy of not hiding anything: while other coding agents hide information as models improve (e.g. not showing number of lines read), nigiri leaves you in control. Tokens, cost and model are always in the status bar, and `/usage` breaks it down per model.
* UI fits everything well on my small screen laptop.
* Full visibility of subagents: each subagent gets its own "chat window", navigable with `/tasks` (Ctrl-X). Type into a running subagent's window to queue a message, or stop it with Ctrl-S.
* Rewind on Escape-Escape (no code rewind yet, chat history only). Ctrl-F in the rewind picker forks the session at that prompt instead, and `/fork` copies the whole session.
* Resume sessions with `-c` / `-r <id>`, or browse them with Ctrl-P. `nigiri session export` / `import` moves one to another machine.
* A `memory` tool to keep long term context: just tell nigiri to remember something (sometimes it uses it automatically). Managed via `/memory` (view / edit / delete memories).
* Plan mode. Ctrl-T shows the plan, Ctrl-O opens it in your editor.
* `/btw` to run a command with the chat history without interfering with the current session.
* Run bash commands using `!`, or `!!` if you want nigiri not to know about it.
* Fuzzy search with Ctrl-F.
* Attach images in prompts, rendered inline in terminals that support it.
* 33 themes, plus a `system` one that uses your terminal's own colors. Give it a light and a dark theme and it picks by your terminal's background.
* Notifications when a turn ends or nigiri needs your answer (OSC 777, OSC 9, terminal bell, or a desktop notification).
* Skills & MCPs (stdio or HTTP, with OAuth).
* `/cd` to change dir.
* `nigiri update` to get the latest release, `nigiri rollback` if it broke something.

### Safety

* Sensible permission system - when the agent runs `git diff && rm -rf /`, what do you think happens in your current coding agent? It treats it as `git *`. Nigiri uses tree-sitter to parse the bash command and figure out the permissions requested are `git *` and `rm *`. Disable with `--yolo`.
* Folder trust - a freshly cloned repo can ship a `.nigiri/` dir with an `init.lua`, MCP servers and a `.env`. None of it loads until you trust the folder. Its permission `deny` rules apply anyway, so a repo can only make the agent more restricted.
* SSRF protection on `webfetch` calls.

### Lua plugins

* Extend with neovim like Lua plugins - [Builtin plugins](https://github.com/ruivieira/nigiri/tree/main/plugins).
* Every builtin tool (`read`, `bash`, `edit`, even `batch`) is a Lua plugin, so anything nigiri does out of the box your plugin can do too: tools, slash commands, keymaps, UI, providers.
* Install packages from git with `nigiri.pack.add`. They get locked to a commit in `pack-lock.json`, so you can commit it with your dotfiles.
* Hooks to rewrite a tool call before it runs, or filter its output before the model sees it (e.g. redacting secrets).

### Outside the TUI

* Use `--print --output-format stream-json` to run UI-less. Output is compatible with Claude Code, so you can replace your existing solutions. `--input-format stream-json` speaks the Claude Code SDK protocol.
* ACP, for editors like Zed. See [below](#acp).
* Opt-in OpenTelemetry export, same format as Claude Code's.

### Supported providers

| Provider | How to auth |
|---|---|
| Anthropic | `ANTHROPIC_API_KEY` only (using OAuth is against TOS). Bedrock supported via `CLAUDE_CODE_USE_BEDROCK=1`. |
| OpenAI | `OPENAI_API_KEY`, or OAuth via `nigiri auth login openai` |
| xAI | `XAI_API_KEY`, or OAuth via `nigiri auth login xai` |
| Google | `GEMINI_API_KEY` |
| Copilot | `GH_COPILOT_TOKEN`, an existing GitHub Copilot sign-in at `~/.config/github-copilot/`, or `nigiri auth login copilot` to import one |
| Ollama | `OLLAMA_HOST` for local (e.g. `http://localhost:11434`), or `OLLAMA_API_KEY` for cloud |
| llama.cpp | `LLAMA_CPP_HOST` (e.g. `http://localhost:8080`), optionally `LLAMA_CPP_API_KEY` |
| Mistral | `MISTRAL_API_KEY` |
| Z.AI | `ZHIPU_API_KEY` |
| DeepSeek | `DEEPSEEK_API_KEY` |
| OpenRouter | `OPENROUTER_API_KEY` |
| Requesty | `REQUESTY_API_KEY`. Set `REQUESTY_BASE_URL=https://router.eu.requesty.ai/v1` for the EU region. |
| Synthetic | `SYNTHETIC_API_KEY` |
| Regolo | `REGOLO_API_KEY`. EU-hosted open-weight models. |
| TensorX | `TENSORX_API_KEY` |
| OpenCode Zen | `OPENCODE_API_KEY`, or the free `public` key for zero-cost models. Models from the models.dev catalog. |
| OpenCode Go | `OPENCODE_API_KEY`. Models from the models.dev catalog. |
| Aperture | `APERTURE_HOST` (e.g. `https://your-host.tailnet.ts.net`). No API key needed, Tailscale handles auth. |

Anything else that speaks the OpenAI or Anthropic API can be added as a custom provider in config.

**Plugin providers** - a Lua plugin can register a provider with `nigiri.provider.register`, and its models behave like any built-in provider's. Handy for a company gateway behind SSO.

## ACP

Run `nigiri acp` or configure your ACP supporting editor to use nigiri, e.g. in [Zed](https://zed.dev/)'s `settings.json`:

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
