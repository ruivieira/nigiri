local SKILL_FILE = "SKILL.md"
local MAX_SKILL_DEPTH = 16
local NOT_FOUND = "skill not found: "
local REFERENCE_FILE = "lua-api.md"
local REFERENCE_UNAVAILABLE = "(unavailable; full reference inlined below)"
local shorten_path = require("@nigiri/shorten_path")
local ToolView = require("@nigiri/tool_view")
local helpers = require("skill_helpers")
local router = require("router")
local parse_frontmatter = helpers.parse_frontmatter
local skill_fields = helpers.skill_fields
local string_list = helpers.string_list
local format_output = helpers.format_output
local parse_output = helpers.parse_output

local PROJECT_SKILL_DIRS = {
  ".nigiri/skills",
  ".claude/skills",
  ".opencode/skills",
  ".agents/skills",
}
local GLOBAL_SKILL_DIRS = {
  ".claude/skills",
  ".config/opencode/skills",
  ".agents/skills",
}

local function scan_skill_dir(dir, skills, scope)
  local entries = nigiri.fs.dir(dir, { depth = MAX_SKILL_DEPTH })
  if not entries then
    return
  end
  for _, entry in ipairs(entries) do
    local rel, kind = entry[1], entry[2]
    local parent = nigiri.fs.dirname(rel)
    if kind == "file" and parent and parent ~= "" and nigiri.fs.basename(rel) == SKILL_FILE then
      local skill_path = nigiri.fs.joinpath(dir, rel)
      local content = nigiri.fs.read(skill_path)
      if content then
        local fm, body = parse_frontmatter(content)
        if body and #body > 0 then
          local name, description = skill_fields(fm, nigiri.fs.basename(parent))
          skills[name] = {
            name = name,
            description = description,
            content = body,
            source = content,
            tags = string_list(fm.tags),
            requires = string_list(fm.requires),
            scope = scope,
            trust = scope == "project" and "untrusted" or "trusted",
            location = skill_path,
          }
        end
      end
    end
  end
end

local function find_project_ancestors()
  local cwd = nigiri.uv.cwd()
  if not cwd then
    return {}
  end
  local dirs = { cwd }
  if nigiri.fs.metadata(nigiri.fs.joinpath(cwd, ".git")) then
    return dirs
  end
  for _, parent in ipairs(nigiri.fs.parents(cwd)) do
    dirs[#dirs + 1] = parent
    if nigiri.fs.metadata(nigiri.fs.joinpath(parent, ".git")) then
      break
    end
  end
  return dirs
end

local opts = nigiri.api.register_options({
  plugin_dev = { default = true, desc = "Offer the builtin nigiri-plugin-dev skill for writing nigiri plugins." },
  router = { default = "catalog", desc = "Skill catalogue routing preset: catalog, on_demand or lexical." },
})

local ok, builtin, reference = pcall(function()
  return require("plugin_dev"), require("plugin_dev_reference")
end)
if not ok then
  nigiri.log.warn("builtin plugin_dev skill unavailable: " .. tostring(builtin))
  builtin = nil
end

local function resolve_builtin_content()
  local state = nigiri.env.state_dir()
  if state then
    local dir = nigiri.fs.joinpath(state, "docs")
    local path = nigiri.fs.joinpath(dir, REFERENCE_FILE)
    local _, err = nigiri.fs.mkdir(dir, { parents = true })
    if not err then
      _, err = nigiri.fs.write(path, reference.content)
    end
    if not err then
      return (builtin.content:gsub(builtin.reference_placeholder, function()
        return path
      end))
    end
    nigiri.log.warn("failed to write lua api reference to " .. path .. ": " .. tostring(err))
  end
  local content = builtin.content:gsub(builtin.reference_placeholder, REFERENCE_UNAVAILABLE)
  return content .. "\n---\n\n" .. reference.content
end

local function discover_skills()
  local skills = {}
  local scanned = {}

  local function scan(dir, scope)
    local normalized = nigiri.fs.normalize(dir)
    if scanned[normalized] then
      return
    end
    scanned[normalized] = true
    scan_skill_dir(dir, skills, scope)
  end

  if builtin and opts.plugin_dev then
    skills[builtin.name] = {
      name = builtin.name,
      description = builtin.description,
      content = builtin.content,
      source = builtin.content,
      tags = {},
      requires = {},
      scope = "builtin",
      trust = "trusted",
      location = "builtin:" .. builtin.name,
      resolve = resolve_builtin_content,
    }
  end

  local config = nigiri.env.config_dir()
  if config then
    scan(nigiri.fs.joinpath(config, "skills"), "user")
  end

  local home = nigiri.uv.os_homedir()
  if home then
    for _, rel in ipairs(GLOBAL_SKILL_DIRS) do
      scan(nigiri.fs.joinpath(home, rel), "user")
    end
  end

  for _, ancestor in ipairs(find_project_ancestors()) do
    for _, rel in ipairs(PROJECT_SKILL_DIRS) do
      scan(nigiri.fs.joinpath(ancestor, rel), "project")
    end
  end

  return skills
end

local router_state = router.install({ preset = opts.router, discover = discover_skills })

local function view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.other) or 3, keep = "head" }
end

-- Live call and restore both draw from the llm text, so the two views
-- cannot drift. Nil when the text is not a skill listing.
local function skill_view(output, ctx)
  local location, content = parse_output(output)
  if not location then
    return nil
  end

  local buf = nigiri.ui.buf()
  local view = ToolView.new(buf, view_opts(ctx))
  buf:on("click", function()
    view:toggle()
  end)
  view:set_highlight(content, location:match("%.([^%.]+)$") or "md")
  view:finish()

  local header = nigiri.ui.buf()
  header:line({ { shorten_path(location), "path" } })
  return { body = buf, header = header }
end

local boot_skills = discover_skills()
local function skill_count(skills)
  local n = 0
  for _ in pairs(skills) do
    n = n + 1
  end
  return n
end
nigiri.api.set_stats({ skills = skill_count(boot_skills) })
local description = "Load a skill that provides instructions and workflows for specific tasks."
  .. router_state.boot_render(boot_skills)

local schema
if router_state.supports_query then
  schema = {
    type = "object",
    properties = {
      name = { type = "string", description = "Name of the skill to load" },
      query = { type = "string", description = "Search query for matching skills" },
    },
  }
else
  schema = {
    type = "object",
    properties = {
      { name = "name", type = "string", description = "Name of the skill to load", required = true },
    },
  }
end

nigiri.api.register_tool({
  name = "skill",
  kind = "read",
  description = description,
  permission = "fs_read",
  schema = schema,

  header = function(input)
    return input.name or input.query
  end,

  restore = function(_input, output, _is_error, ctx)
    return skill_view(output, ctx) or ToolView.restore(output, view_opts(ctx))
  end,

  handler = function(input, ctx)
    local name = input.name
    if not name then
      if not router_state.supports_query then
        return { llm_output = "error: name is required", is_error = true }
      end
      local query = input.query
      if query == nil then
        return { llm_output = "error: name or query is required", is_error = true }
      end
      if type(query) ~= "string" or query:match("^%s*$") then
        return { llm_output = "error: query is required", is_error = true }
      end
      local skills = router_state.catalog_slot()
      local hits = router_state.select_slot(skills, query)
      return { llm_output = router_state.search_output(skills, query, hits) }
    end

    local skills = router_state.catalog_slot()
    local skill = skills[name]
    if not skill then
      local available = router_state.render_slot(skills)
      return { llm_output = NOT_FOUND .. name .. available, is_error = true }
    end
    if skill.resolve then
      skill.content = skill.resolve()
    end

    local llm_output = format_output(skill.location, skill.content)
    local result = skill_view(llm_output, ctx)
    result.llm_output = llm_output
    return result
  end,
})
