+++
title = "Plugins"
weight = 23
[extra]
group = "Guides"
+++

# Writing nigiri plugins

Nigiri plugins are plain Lua files (Luau) that run inside nigiri. A plugin can
register tools the LLM calls, slash commands, keymaps, prompt hints,
[LLM providers](/docs/providers/#plugin-providers), and custom UI. Everything
lives under the global `nigiri` table. The full API reference is at the end of
this document.

## Where plugin code goes

Plugins live in the nigiri config dir. There are two of them, same layout:

- `~/.config/nigiri/` - global, every project
- `<project>/.nigiri/` - this project only

```
init.lua        the only file nigiri runs; require()s plugins, calls nigiri.setup()
lua/<name>.lua  plugin modules, loaded by require("@self/lua/<name>")
plugin.toml     permission grants for every Lua file in the dir
```

Nothing under `lua/` loads on its own. `require` takes a Luau path, without
the extension:

- `@self/` is the directory of the `init.lua` that calls it, so `init.lua` loads
  `lua/browser.lua` with `require("@self/lua/browser")`.
- `./` and `../` start from the file that calls it: `lua/acme/tools.lua` loads
  `lua/acme/http.lua` with `require("./http")`. In an `init.lua` they start one
  directory higher, which is how Luau reads them.
- `@nigiri/` is the helpers that ship with nigiri, like `require("@nigiri/truncate")`.

`require` cannot reach files outside `lua/`. Neovim-style dot names work too and
give the same module: `require("acme.tools")` is `lua/acme/tools.lua`.

A module can call `nigiri.fs` and the other async APIs at its top level. In a
`require` cycle, the `require` that closes the cycle returns `true` rather than
the module.

## Creating a plugin

1. Write the code in `~/.config/nigiri/lua/<name>.lua`. The `nigiri` global is
   already there, nothing to import. For a project-only plugin use
   `<project>/.nigiri/` here and in every step below.

```lua
nigiri.api.register_tool({
  name = "hello",
  description = "Say hello to a name.",
  parameters = { type = "object", properties = { name = { type = "string" } }, required = { "name" } },
  handler = function(args)
    return { llm_output = "hello " .. args.name }
  end,
})
```

2. Load it from `~/.config/nigiri/init.lua`, creating that file if missing:

```lua
require("@self/lua/hello")
```

3. Grant the permissions it needs in `~/.config/nigiri/plugin.toml`, creating
   that file if missing. Without the file every gated call is denied.

```toml
[permissions]
fs_read = true
run = true
```

4. Run `/reload`, then read the log as described below, to see that it loaded
   and what it printed.

Leave `nigiri.api.register_options` to bundled plugins: nigiri rejects a
`plugins.<name>` table for a plugin it does not ship, and startup fails. Keep
settings in a local table, or export a `setup(opts)` function `init.lua` calls.

## Permissions and plugin.toml

Sensitive APIs are gated per plugin file, and a plugin without a
`plugin.toml` next to it gets nothing. The gates and the file format are
in [the reference](/docs/lua-api/#plugin-permissions). Set
`min_nigiri_version` there when a plugin needs a newer Nigiri Lua API.

## Script plugins

A plugin can also run a persistent external script in any language and offer
its tools to the model. Register it with `nigiri.api.register_script_tool` in
`init.lua` or a Lua plugin. The script speaks NDJSON on stdin and stdout.
See [Script plugins](/docs/script-plugins/) for the protocol, permissions and
examples.

## Databases

Lua plugins can open SQLite databases and run SQL through
`nigiri.db`. See [Database](/docs/database/) for handles,
parameters, read-only access, backends and permissions.

## Kubernetes

Lua plugins talk to Kubernetes clusters through `nigiri.k8s`. See
[Kubernetes](/docs/kubernetes/) for the guide and the [Lua API
reference](/docs/lua-api/#nigiri-k8s) for signatures and options. The `k8s`
permission in `plugin.toml` grants access to the API and to the exec
credential helpers the kubeconfig configures.

## Development loop

`/reload` rebuilds plugins and config in place, no restart needed. Until it
runs, an edited plugin is still the old one.

To debug, add `nigiri.log.info|warn|error(...)` calls. They write to `nigiri.log`
in the dir `nigiri.env.logs_dir()` returns (Linux: `~/.local/logs/nigiri/`). The
log keeps `info` and above. Set `NIGIRI_LOG=debug` to also keep `nigiri.log.debug`,
or `NIGIRI_LOG=nigiri_lua=trace` to narrow it to one target. When a backtrace comes
out useless, start nigiri with `--no-jit`: plugins then run on the interpreter,
with full debug info.

## Conventions

- Fallible runtime calls return a `(value, err)` pair. Check `err` before using `value`.
- Tool handlers report failures with `{ llm_output = "error: ...", is_error = true }`, not by raising.
- The model picks tools by reading `description`, so state precisely what the tool does and when to use it.
- Give each parameter its own schema field. Models copy a usage line like `` `write path content` `` into a string field.
- Reusable helpers ship with nigiri; see "Shared helper modules" in the API reference.

## A complete real example

The bundled `glob` tool, verbatim: schema, header and restore hooks, error
handling, LLM output truncation, collapsible UI view. It is a bundled plugin,
so it opens with `register_options`, which your own plugin skips:

```lua
local truncate = require("@nigiri/truncate")
local ToolView = require("@nigiri/tool_view")
local shorten_path = require("@nigiri/shorten_path")
local model_path = require("@nigiri/model_path")
local output_limits = require("@nigiri/output_limits")

local NO_FILES_FOUND = "No files found"
local FILE_COUNT_FMT = "%d files"
local ONE_FILE = "1 file"

local opts = nigiri.api.register_options(output_limits.extend({
  search_result_limit = { default = 100, min = 10, desc = "Max files the model sees per search." },
}))

local function glob_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.grep) or 3, keep = "head" }
end

nigiri.api.register_tool({
  name = "glob",
  permission = "fs_read",
  kind = "search",
  description = [[Find files by glob pattern.

- Respects .gitignore. Matches dotfiles.
- Returns paths sorted by modification time (newest first), relative to the cwd, or absolute outside it.
- Prefer speculative parallel searches over sequential rounds of glob+grep.]],

  schema = {
    type = "object",
    properties = {
      { name = "pattern", type = "string", description = "Glob pattern (e.g. **/*.rs, src/**/*.ts)", required = true },
      { name = "path", type = "string", description = "Directory to search in (default: cwd)" },
    },
  },

  header = function(input)
    local buf = nigiri.ui.buf()
    local spans = { { shorten_path(input.pattern or ""), "tool" } }
    if input.path then
      spans[#spans + 1] = { " in ", "dim" }
      spans[#spans + 1] = { shorten_path(input.path), "path" }
    end
    buf:line(spans)
    return buf
  end,

  restore = function(_input, output, _is_error, ctx)
    return ToolView.restore(output, glob_view_opts(ctx))
  end,

  handler = function(input, ctx)
    local pattern = input.pattern
    if not pattern then
      return { llm_output = "error: pattern is required", is_error = true }
    end

    local max_lines, max_bytes = output_limits.resolve(opts, ctx)

    local files, err = nigiri.fs.glob(pattern, {
      path = input.path,
      gitignore = true,
      sort = "mtime",
      limit = ctx:output_mode() == "compact" and opts.search_result_limit or nil,
    })

    if not files then
      return { llm_output = "error: " .. err, is_error = true }
    end

    if #files == 0 then
      return { llm_output = NO_FILES_FOUND, annotation = FILE_COUNT_FMT:format(0) }
    end

    local lines = {}
    for i, f in ipairs(files) do
      lines[i] = model_path(f)
    end
    local text = table.concat(lines, "\n")
    local llm_output = truncate(text, max_lines, max_bytes)

    local buf = nigiri.ui.buf()
    local view = ToolView.new(buf, glob_view_opts(ctx))
    for _, line in ipairs(lines) do
      view:append(line)
    end
    view:finish()
    buf:on("click", function()
      view:toggle()
    end)

    return {
      llm_output = llm_output,
      body = buf,
      annotation = #files == 1 and ONE_FILE or FILE_COUNT_FMT:format(#files),
    }
  end,
})
```

## Full API reference

Every module, function, and method is in the [Lua API reference](/docs/lua-api/).
The agent gets the same document on disk through the builtin
`nigiri-plugin-dev` skill, so asking it to write a plugin for you works
without pasting any of this.
