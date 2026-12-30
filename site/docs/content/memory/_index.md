+++
title = "Memory"
weight = 21
[extra]
group = "Guides"
+++

# Memory

Memory keeps durable facts across sessions: who the user is, project conventions, gotchas, and decisions. Facts are `fact` views in an event-memory SQLite database at `<state_dir>/memory.db` (`~/.local/state/nigiri/memory.db` on Linux and macOS, `%APPDATA%\nigiri\memory.db` on Windows) unless `memory.path` points at another database file. The backend is selected with `memory.backend` (`sqlite`, the default). The database uses FTS5 for search and WAL mode so the TUI, subagents, and the CLI can share one file.

## Scopes

Each fact belongs to one scope:

- **project** is tied to the current project id, derived from the git root. Project gotchas and conventions go here.
- **user** is global across projects. User preferences and identity go here.

A fact has a readable slug id such as `quiet-harbor`, a title, content, optional tags, a source (`agent`, `review`, or `migrated`), timestamps, and a version that increments on update. The model references ids when it updates or deletes a fact.

## Injection

At the start of every session, Nigiri renders a bounded block of facts into the system prompt with event-memory's `BudgetedRenderer`:

```
## Memory

### User (who you are)
- prefers Python for CLI tools; values pragmatic solutions
### Project (this codebase)
- Quarto convention: plot blocks use `#| echo: false`, each gets `fig-cap`
- +2 more (use memory search)
```

User-scoped views render under `### User (who you are)` and project views under `### Project (this codebase)`, newest first. Each view is one line, `title: collapsed body`, plus a citation marker when the view has citations. A scope's character budget counts those rendered view lines; views that do not fit are omitted from the block and counted in a `- +N more (use memory search)` line. They are never deleted from the store.

The injection is frozen into the prompt frame for the session. Facts written mid-session reach the model as a compact context update on its next run, and the next session or compaction renders a fresh block. Requests stay append-only and the prompt cache stays intact.

## The memory tool

The agent reads and writes facts with the `memory` tool:

| Command | Parameters | Notes |
|---|---|---|
| `list` | `scope?` | ids, titles, and bodies for consolidation |
| `search` | `query`, `tags?`, `scope?`, `limit?` | FTS5 bm25 ranking, falls back to substring match |
| `add` | `title`, `content`, `tags?`, `scope?` | budget-checked, default scope `project` |
| `update` | `id`, `title?`, `content?`, `tags?` | increments the version |
| `delete` | `id` | removes the fact |

An `add` or `update` that would exceed a scope's budget fails with the current facts echoed back and a consolidate instruction. Rewrite or remove existing facts, then retry.

All writes share one funnel: the tool, the review pass, and the CLI call the same Rust store, so budgets and slug ids apply everywhere. There is no supported way to edit the database by hand.

## Background review

Set `memory.review.enabled = true` to let Nigiri review the conversation periodically and save facts the agent did not save itself. Every `interval` user turns, at most once per session, the plugin spawns a background subagent on the weak model tier (`memory.review.model` overrides the model). The subagent gets only the memory tool, a fresh memory block, and a bounded tail of the transcript (`memory.review.max_chars`). Its writes are recorded with source `review`. The review is off by default.

## Configuration

```lua
nigiri.setup({
    memory = {
        enabled = true,
        project_enabled = true,
        user_enabled = true,
        project_char_limit = 2200,
        user_char_limit = 1375,
        backend = "sqlite",
        path = "~/Sync/memory.db",
        review = {
            enabled = false,
            interval = 10,
            max_chars = 24576,
            model = "",
        },
    },
})
```

## Inspecting and editing

Type `/memory` in the TUI to open the picker. Enter opens the fact in a scrollable modal (arrows or `j`/`k`, `PgUp`/`PgDn`, `g`/`G`; `Esc`, `q` or Enter closes it), Ctrl+D deletes it.

The CLI works directly on the default backend and database without starting the Lua runtime, so it ignores `memory.path` and `memory.backend`:

```
nigiri memory list [--project <dir>] [--scope user|project]
nigiri memory show <id>
nigiri memory search <query>
nigiri memory delete <id>
nigiri memory reset [--scope user|project] [--yes]
```

## Migration

On open, rows from the legacy `facts` table are copied into event-memory `fact` views, preserving scope, project, title, content, tags, source, and timestamps. Legacy timestamps are converted to milliseconds, so any sub-millisecond precision is not preserved. The copy is idempotent: ids that already have a view are skipped, and the old `facts` table, its FTS index, and its triggers are left untouched. View versioning is reset to 1 because event-memory owns view versions. Once migrated, writes from older Nigiri builds to the legacy `facts` table are rejected with an upgrade error, so mixed versions cannot silently diverge.

On first use of a project, Nigiri also imports legacy Markdown notes from `<state_dir>/projects/<project-id>/memories/*.md` once. The file name becomes the title, the body becomes the content, and frontmatter `tags:` (or the file stem) become tags. The original files are left untouched.
