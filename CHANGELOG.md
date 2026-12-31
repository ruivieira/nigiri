# Changelog

Entries start at the maki fork (`maki-fork`). Upstream changes are synced from maki; downstream changes are specific to nigiri.

## [Unreleased]

### Downstream (nigiri)

#### Added

- The `@` completion popup lists directory entries for scoped paths (`~`, `~/`, `./`, `../`, nested relative paths ending in `/` and absolute paths). It keeps the typed prefix, matches against the last segment, and accepts directories with a trailing `/` and no space, reopening the popup for the next segment. Unscoped queries keep the whole-tree `nigiri.fs.fuzzy_files` search.
- The `zfork` built-in plugin adds `/zfork`, which forks the focused session into a new zellij pane: the copy runs as its own `nigiri --fork-session` process in the session's working directory, from the stored transcript, and the pane is named after the session's title. The plugin holds the `run`, `env` and `fs_read` permissions, and the commands reference lists it (#44).
- The `nigiri.k8s` Lua API exposes generic Kubernetes primitives through the `kube` client: client setup from kubeconfig or in-cluster config, lazy discovery with explicit `plural` and `scope` bypass, get, list, create, replace, merge/strategic/JSON patch, server-side apply, delete, watch handles, and pod log streams. Every call requires the new `k8s` plugin permission, which also covers kubeconfig exec credential plugins, and the new Kubernetes guide documents the API.

## [0.0.3] - 2026-12-30

### Upstream (maki)

#### Changed

- zbus is updated to 6.9.0 and 5.19.1 for RUSTSEC-2026-0724 and to 6.11.0 for RUSTSEC-2026-0740, where a single D-Bus message could exhaust memory or panic (#42).

#### Fixed

- An allow removed in `/permissions` stays removed: "Allow always" rules live in the permissions file alone instead of leaving a second copy stored with the session, a `/reload` with a broken `init.lua` uses the rules the files have, a `permissions.toml` that cannot be read keeps the denies from before, and saved denies stay stored with their session (#42).
- Mistakes in a `permissions.toml` are reported when nigiri starts and after each `/reload`, in a dialog in the UI and on stderr for `nigiri -p`, the SDK, ACP and the other subcommands: wrong types, misspelled keys such as `denny`, a list above all sections and a wrong `default` are named with file and key, and a section with a wrong value keeps its denies while its allows no longer count (#42).
- A todo list is cleared only when a turn ends normally and no item is pending or in progress; a cancel, an interrupt or a move to the background keeps the panel up (#42).
- A background result that lands while the chat is idle is no longer lost to a `/reload`, a quit, `/new` or Esc in that moment: it stays in the mailbox until a run posts it, and a resumed session reports when one was lost (#42).
- The command line of a finished `bash` call keeps its syntax colors; the same race could hit any tool that highlights its output after it answers, like `write` and `edit` (#42).
- On macOS a kill also ends a process whose fork was still under way when its group was signalled, so a `!` command, a plugin job or a stopped MCP server no longer leaves it running (#42).
- Call ids count only within their own session, so two tabs with same-numbered calls can no longer move, click or stop each other's background tasks, `task_stop` and `ctx:background()` act on the right call, and `nigiri.session.notify` and `nigiri.session.request_compact` with a `task` work for every subagent (#42).
- Lua plugin tool schemas accept an array form for `properties` that preserves the author's property order, which constrained-decoding engines need to build grammars without malformed tool calls; the map form still works, built-in plugins declare their properties in the ordered form, and provider-facing JSON still uses an object (#42).
- `html_to_markdown` drops the data of embedded images, `code_execution` lists more of the modules it can import, and `grep` with `count` respects `limit` and shortens paths (#42).
- An automatic compaction owed after a deferred save is no longer dropped when the gauge dips under the threshold between measurements (#42).

### Downstream (nigiri)

#### Added

- The `nigiri.text.trim` Lua API strips leading and trailing whitespace, Unicode included, from a string, with invalid UTF-8 replaced by U+FFFD (#27).
- The `nigiri.db` Lua API creates or opens SQLite and in-memory databases, runs single-statement SQL with positional parameters, closes handles, and supports read-only handles. Calls are gated by `fs_read` and `fs_write`, and the database guide and regenerated Lua API docs cover the API (#28).
- The `nigiri.json.to_toon` Lua API converts JSON to TOON with the `toon-format` crate, returning a `(toon, err)` pair, and a new guide covers it (#31).
- `/tools` opens a searchable list of registered tools with a scrollable detail view showing description, source plugin, language, path, reach, audiences, kind, parameters and enabled state. Tool registrations record their language, file path or script command line, and the commands reference lists `/tools` (#32).
- The `nigiri.fn.run(argv, opts)` Lua API runs a command from an argv list without a shell and waits for it to finish, returning `{ ok, exit_code, stdout, stderr, truncated }` plus `detail` on failure. Options cover `cwd`, `env`, `tail` (default 1024), `timeout_ms` (default 30000), `stdout` (a file path requiring `fs_write`, or `false`) and `scope`; a timed-out process is killed, and scope defaults to the active task when one owns jobs and otherwise to `"plugin"`. The Lua API reference and README document it.
- The `nigiri.fs.mkdtemp(parent, opts)` Lua API creates a uniquely named directory under `parent` atomically, returning its absolute path or `nil` and an error. Options cover `prefix` (default `"tmp-"`), `suffix` and `parents` (create missing parent directories first); it requires `fs_write`. The Lua API reference and README document it.
- The `nigiri.fs.realpath(path)` Lua API resolves a path to its canonical absolute form, following symlinks and normalising `.` and `..` segments, expanding `~/` and stripping Windows extended prefixes. It requires `fs_read` and returns `nil` plus an error for missing paths, symlink failures, canonicalisation errors and non-UTF-8 results. The Lua API reference and README document it.
- The `nigiri.todo` Lua API manages tasks in a Taskwarrior-compatible sqlite database with `add`, `list`, `get`, `modify`, `done`, `delete` and `undo`. A database is a directory holding one `taskchampion.sqlite3` (the Taskwarrior 3 format) created by the first write; tasks are addressed by uuid, every mutating call is one undo step (an empty `modify` changes nothing and records none), dates accept unix seconds, RFC 3339 or `YYYY-MM-DD`, and calls are gated by `fs_read` and `fs_write`. The Lua API reference and README document it (#40).

#### Removed

- The Python plugin runtime (`nigiri-python`) is removed: in-process Python plugins, their `nigiri.api` module, the `pyo3` dependency and the `python` entry in `/plugin`. Lua plugins, script plugins and the `code_execution` Python sandbox are unchanged (#39).

#### Changed

- Local build tooling is lighter on many-core machines: `make test` runs the workspace suite with incremental compilation off and build jobs capped (override with `JOBS=`), `just install` builds in-tree from the warm `target/` instead of `cargo install --path .`'s isolated tmp build, and both install targets strip the installed copy while `target/` keeps the unstripped binary. `make install-debug` installs a dev-profile build for debugging (#36).

## [0.0.2] - 2026-12-25

### Upstream (maki)

#### Added

- Per-provider and per-model thinking levels and context windows: `provider.models` in `init.lua` takes entries keyed by a provider slug or a qualified `provider/model-id`, with `thinking` and `context_window` fields. The settings apply in the TUI, `-p`, SDK and ACP, and a `/thinking` choice made in the session still wins (#15).
- `agent.compaction_keep_recent` keeps the newest messages verbatim after a compaction summary; it defaults to 0 (disabled) (#18).
- `plugins.task.allow_model_tier = false` hides the subagent model tier input and ignores any tier a call passes (#15).
- `ui.transparent_background = true` paints the terminal's own background so theme opacity, blur or a background image shows through (#21).
- MCP OAuth: `client_id` and `client_secret` now expand `${VAR}`, and `oauth.auth_params` adds extra parameters to the authorisation URL while refusing the OAuth parameters Nigiri sets itself (#18).
- Notifications use OSC 777 with a title and body on supporting terminals (Ghostty, Kitty, Rio, Warp, WezTerm) with rio detection; iTerm2 keeps OSC 9, `notifications = "osc9"` forces the old sequence, and OSC 9 bodies can no longer start with a digit (#18).
- Lua plugins: `nigiri.agent.session` accepts `fork = id` to fork a live chat into a subagent that shares its prompt cache, system prompt and tool array (with `audience`, `only` and `mcp` narrowing what may run), and prompt results report `cache_read_input_tokens` and `cache_creation_input_tokens` (#21).
- Lua jobs support `stdin = "pipe"` with `chansend` and `chanclose`, and `TurnComplete` events now carry per-response `usage`, `duration_ms` and `ttft_ms` (#21).
- ACP question choices expose a free-text companion field for "other" answers (#21).
- Synthetic reads models, prices, limits and capabilities from its `/models` API, with tier aliases `syn:large:vision`, `syn:large:text` and `syn:small:text`; `nigiri auth login` now starts on `syn:large:text` (#21).
- Provider discovery additions: OpenCode Console BYOK models listed as `opencode/console-<connection>/<model>`, NVIDIA Dynamo `context_window`, LiteLLM `max_input_tokens` and `max_output_tokens`, llama.cpp partial metadata, `discover_models` providers listed in headless sessions, rows with no text output dropped from listings, and `reasoning_effort` sent for custom OpenAI models with `supports_thinking = true` (#9, #15, #18, #23).

#### Changed

- The `read` tool now requires `offset`; a missing or null offset returns a hint explaining how to start at the top (#23).
- `index` covers shell startup dotfiles (`.bashrc`, `.bash_profile`, `.zshrc`, `.profile`, `.bash_aliases`), shows more C detail (file-scope variables, macro bodies), reports full test block ranges, and returns a note pointing to `read` when it has nothing to list (#9, #18).
- `nigiri -p` now exits with status 1 when a run fails (#18).
- Task rows and batch children always show `provider/model`; failed children show the reported error instead of a green "Done!", the reason may wrap, and batch rows, separators and live task cards use the full terminal width (#18).
- The question form sizes to its content, Alt+Q hides it behind a one-row notice and restores it, and a hidden form no longer covers the chat input (#18).
- The slash command palette refreshes when MCP prompts or Lua commands arrive, keeps the highlighted command as new matches arrive, takes Enter on the checked match, and input history saves commands run from the palette (commands without arguments stay out) without trapping recalls in the palette (#18, #23).
- Terminal integration: scrollbars drag with the mouse, iTerm2 over SSH is detected and iTerm2 3.7.10+ uses Kitty graphics for inline images, mosh is no longer mistaken for a direct iTerm2 session, and cell size changes drop cached images (#18, #23).
- Build and CI: removed the OpenBSD build workaround, fixed artefact stamping on macOS, made the CI check fail when any job fails, and bumped lute and stylua (#18, #21).

#### Fixed

- Model refusals are now a distinct stop reason (Anthropic `refusal`, OpenAI `content_filter`, Gemini safety finishes): a refused turn is no longer nudged or retried, partial output and tool calls are dropped, and the user is told to rewind or switch models. Gemini replies stopped for recitation are kept (#18, #23).
- Encrypted reasoning is replayed verbatim only to the provider and model that wrote it and only under `replay_reasoning`; xAI no longer stores blobs and switching provider or model drops them (#18).
- Size refusals first retry with a halved output budget (up to twice) instead of compacting, and only compact when the error blames the prompt (#18).
- Tool call and schema fixes: cut tool calls are never kept with null input (older sessions are repaired and Gemini calls without arguments work); the JSON repair of stringified tool arguments is removed, raw line breaks are accepted and valid JSON in a string still works; typeless `enum` and `const` schemas infer the type their literals imply for Gemini/Vertex and MCP tools (#18).
- Thinking and effort handling: refused fields are remembered per field and value, custom OpenAI retries without the effort however the gateway words its refusal, `requires_thinking` sends the effort, and a `provider.models` context window is no longer beaten by the global ceiling (#18, #23).
- `max_continuation_turns` counts only consecutive cut turns, a retry continues with a short user message, subagent prompts join cut parts, and a Lua subagent naming the parent's own model keeps its session context cap (#18, #21).
- Permissions: bash prompts cover substitutions hidden in heredocs, `$()`, backticks, `<(` and `>(`, deny rules still apply to commands on lines that prompt as a whole, a permissions file that cannot be read keeps its rules and reports the error, and inline table rules can be removed and saved (#18, #21, #23).
- OAuth logins open through the loopback server so forwarded browsers reach the callback, and WSL plus HTTPS callbacks open the login URL directly (#21, #23).
- Startup and input: `nigiri.defer_fn` timers fire before the UI is up without blocking plugin loads, `try_recv` no longer parks the Lua thread, text typed while Nigiri starts is kept, and Ctrl+H acts as Backspace when the Kitty keyboard protocol is off (#18, #23).
- Session and data fixes: shell output no longer leaks into a new session in the same tab, the terminal's OSC 7577 resume token is stripped from child processes, restored messages keep their original timestamp, `nigiri usage` no longer counts headless rounds twice, and unconfigured providers log at debug rather than warn (#9, #18, #23).
- Terminal and tool polish: the `write` tool keeps a file's trailing newline when overwriting a whole file, copies also send OSC 52 over SSH and Rex sessions, and prompt inserts keep `after_instructions` off the model line and collapse extra blank lines before the memory hint tags (#18).

### Downstream (nigiri)

#### Added

- `/plugin` opens a picker of installed Python and script plugins, showing each plugin's language, tool count or load error. Selecting a Python plugin calls its `nigiri.api.register_run` handler, and selecting a script calls its `run` method; the output appears in chat (#2, #16).
- Script plugins: `nigiri.api.register_script_tool` starts a long-lived external process in any language that declares tools over NDJSON on stdin and stdout. Specs accept `command`, `args`, `cwd`, `env`, `timeout` and `startup_timeout`, and scripts may implement a `run` method for `/plugin`. Registering a script needs the `run` permission, and each script tool prompts with the script command line as its scope. Scripts stop when their Lua plugin unloads or the TUI exits, a crashed script is not restarted until `/reload`, and a failed handshake records an error without failing the Lua plugin (#16).
- The `blood` theme from the blood-lang.org palette, now the default on first run in place of `ayu_dark` (#11).
- The idle splash shows the sushi logo (🍣) and a startup summary with `skills`, `plugins`, `tools` and `mcp` counts. Plugins report discovered skill counts with `nigiri.api.set_stats()` (#10, #12).
- The `nigiri.memory` Lua API, `nigiri memory` CLI subcommands (`list`, `show`, `search`, `delete`, `reset`) and an opt-in background review pass (`memory.review`) for durable memory facts (#13).
- New `memory` config settings: `enabled`, `project_enabled`, `user_enabled`, `project_char_limit`, `user_char_limit`, `backend`, `path` and `review.*` (#13, #19).

#### Changed

- Repository links, the docs and website, `install.sh`, `install.ps1` and the `nigiri update` release check now point at `ruivieira/nigiri`. The README gained a logo and fork install instructions, and its nigiri.sh links were removed (#1, #3).
- Prompt role labels are now emoji: `🥢` for user messages and `🍣` for assistant messages, replacing `you>` and `nigiri>`. Message search matches the new labels (#5, #11).
- Memory facts move from per-project markdown notes to a SQLite database at `<state_dir>/memory.db` (or `memory.path`), scoped to the user or the current project. Facts have slug ids, FTS5 bm25 search with a substring fallback, per-scope character budgets and session-start injection into the system prompt. The `memory` tool offers `list`, `search`, `add`, `update` and `delete`, and the `/memory` picker views and deletes facts by id. Existing markdown notes are imported once on first use. Facts are stored as event-memory `fact` views, selected with `memory.backend` (`sqlite`, the default), and existing fact rows are migrated to views on open (#13, #19).
- Skills are discovered recursively under each skills root, so a `SKILL.md` at any depth counts (#12).
- CI runs on Linux only, and a `Makefile` adds `build`, `run`, `install` and `clean` targets (#10, #11).

#### Fixed

- Script plugins reject tool-name conflicts across Lua, script and native tools, and a conflicting script fails with an error while the rest of the Lua plugin keeps its tools (#16).
- Script shutdown stops the writer task and reaps the child process. A script server fails when its direct child exits, stdout lines over 8 MiB are rejected, timeouts keep fractional seconds, and error responses from scripts are truncated to the configured output limits (#16).
- Script processes no longer inherit provider API keys from a cached models.dev catalog or from catalog providers the host excludes. Shared CLI credential variables are kept and documented (#16).
- Memory writes are serialised by a database lock, covering budget checks, slug id checks, update read-modify-write and legacy fact migration across processes and openers (#19).
- Legacy markdown note import is crash-safe, search applies its result limit after tag filtering, budget checks count the rendered fact line, and writes from older builds to the legacy `facts` table are rejected after migration (#19).

## [0.0.1] - 2026-12-22

### Downstream (nigiri)

- Initial fork from maki at `maki-fork`: renamed crates/binary/commands/paths from maki to nigiri.
- Added the Python plugin runtime (`nigiri-python`, `examples/python_plugins/hello.py`).
