+++
title = "Skills"
weight = 20
[extra]
group = "Guides"
+++

# Skills

A skill is a short Markdown how-to that the agent loads only when it needs it. The `skill` tool shows the agent what is available, and when it picks one, the file drops into the conversation and the agent follows it.

Write one for anything you keep explaining: how you cut a release, how you write a nigiri plugin, how a PR should look in this repo. `AGENTS.md` is always in context and always costs tokens. A skill costs nothing until it is loaded, only its name and description sit in the tool list. So big skills are fine.

## Where skills live

A skill is a directory with a `SKILL.md` inside. Each root below is searched recursively, so a `SKILL.md` at any depth counts and the directory holding it is the skill. Nigiri looks for them every time the `skill` tool runs (and once at startup, to build the list). When two skills share a name, the one found last wins:

1. The builtin `nigiri-plugin-dev` (if enabled)
2. `~/.config/nigiri/skills/` (Windows: `%APPDATA%\nigiri\skills\`)
3. `~/.claude/skills/`, `~/.config/opencode/skills/`, `~/.agents/skills/`
4. In your project, walking from the current directory up to the `.git` root, at each step: `.nigiri/skills/`, `.claude/skills/`, `.opencode/skills/`, `.agents/skills/`

So project skills beat personal ones, and a skill at the repo root beats one with the same name deeper down. The `.claude`, `.opencode` and `.agents` dirs are there so skills you already wrote for other agents keep working.

[Folder trust](/docs/folder-trust/) does not gate skills. Every project skill
name and description is in the system prompt from startup, trusted or not, so
read a repository's skills before you work in it.

Discovery records each skill's scope and trust metadata: project skills are
marked untrusted, builtin and user skills trusted. The default configuration
does not enforce that metadata, so project skills stay visible as before.

Only `SKILL.md` is read. If you want extra notes, put them in files next to it and link them from the body, like `./notes.md`.

## Writing one

Make a directory under `.nigiri/skills/` and put a `SKILL.md` in it:

```
.nigiri/skills/git-release/SKILL.md
```

```markdown
---
name: git-release
description: Cut a tagged release and open the changelog PR
---

## Steps

1. Read `CHANGELOG.md` and the commits since the last tag.
2. Propose a semver bump and a short release summary.
3. Only tag after the user confirms.
```

The frontmatter is optional. Without it, the directory name is the skill name and the whole file is the body. An empty body is skipped. The `description` is what the model reads when picking a skill, so make it specific.

## How it gets used

The `skill` tool lists every skill it found, the agent calls it with a name and gets the body back. A wrong name errors and reprints the active catalog so the model can pick again.

Skills are not slash commands: typing `/git-release` does nothing unless you also add a [custom command](/docs/commands/#custom-commands). Ask the agent to use a skill, or let it pick one on its own.

## Routing presets

`plugins.skill.router` picks how the `skill` tool advertises and searches skills. The default is `catalog`.

| Preset | Prefix | Search |
| --- | --- | --- |
| `catalog` | The `<available_skills>` list with each name and description, exact current bytes | No query search. Call the tool with `name`. |
| `on_demand` | One `- name` line per skill, optional tags, and a search guidance line | The schema accepts an optional `query` alongside `name` and returns matches to load by name. |
| `lexical` | A compact `<available_skills>` block with clipped descriptions under a character budget | Same query search as `on_demand`. |

Set it in `nigiri.setup`:

```lua
-- ~/.config/nigiri/init.lua
nigiri.setup({
    plugins = {
        skill = { router = "on_demand" },
    },
})
```

An unknown value fails plugin load. The preset changes the tool description and schema, both part of the static prompt prefix. The boot-time tool description, schema and advertised prefix stay fixed for the session, so changing `plugins.skill.router` needs a new session or `/reload`, the same as `/workflow`. Discovery runs on each tool call, so new or changed skill files are visible on the next tool call.

`on_demand` omits descriptions and lists names, optional tags and search guidance. `lexical` retains descriptions clipped to the character budget. Both cost fewer prefix characters than `catalog` as the library grows, rank skills lexically for a query, gain an optional `query` schema field and still load by name. A missing name reprints the active preset's catalog in the error.

A query returns recommended names, and loading by name resolves against the skills discovered on that call. If skill files or a catalog layer change a same-name record between the search and the load, search again.

### Slots

The plugin declares three slots so another plugin can experiment with routing without Rust changes:

- `skill.catalog` returns the discovered skills table used at runtime.
- `skill.render` renders the skills table for the active preset.
- `skill.select` ranks skills for a query and returns `{ name, score, matched_fields }` entries.

The boot-time tool description is built before other plugins can layer these slots, so a layer affects runtime search, error listings and runtime rendering. A layer needs `fs_read`, `session_read` and `session_write`, the same permissions a `tool.skill` hook layer pays. A layer holding only `fs_read` is skipped, so a model query is not exposed to it. To change the prefix itself, set `plugins.skill.router` and start a new session.

## Implementation

Skill discovery, frontmatter parsing and loading stay in the Lua plugin. Rendering and retrieval policies live in the standalone `skill-engine` crate, exposed to Lua as [`nigiri.skills`](/docs/lua-api/#nigiri-skills).

The plugin converts each discovered skill into a record with its name, description, body source, tags, prerequisites, scope, location and trust. `nigiri.skills.render` renders the active preset. The `catalog` preset uses the same Lua renderer as before, so the default bytes stay identical. The `on_demand` and `lexical` presets render compact catalogs through `skill-engine`, and `nigiri.skills.search` runs its BM25F lexical retriever with a character trigram fallback for identifier and path queries.

Each skill record carries a content hash of its source, so a changed file is a changed record. The crate keeps deterministic rendering and retrieval behind replaceable traits and ships an opt-in harness for measuring prefix cost and selection quality. The default preset is `catalog`. Graph, prospective and embedding presets are deferred.

Trust metadata is recorded on records but not enforced by the default preset. Folder trust still does not gate skill visibility.

## The builtin: nigiri-plugin-dev

Nigiri ships one skill, `nigiri-plugin-dev`. It teaches the agent how to write nigiri Lua plugins, and on load it writes the full Lua API reference to a file in the state dir, so the agent can read it in pieces instead of swallowing it whole. It carries the same guide you can read in [Plugins](/docs/plugins/), so "write me a plugin that ..." is usually enough. Turn it off if you never write plugins:

```lua
-- ~/.config/nigiri/init.lua
nigiri.setup({
    plugins = {
        skill = { plugin_dev = false },
    },
})
```
