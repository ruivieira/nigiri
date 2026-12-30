local helpers = require("skill_helpers")

local M = {}

local CATALOG = "catalog"
local ON_DEMAND = "on_demand"
local LEXICAL = "lexical"
local PRESETS = { CATALOG, ON_DEMAND, LEXICAL }
local CATALOG_SLOT = "skill.catalog"
local RENDER_SLOT = "skill.render"
local SELECT_SLOT = "skill.select"
local SCOPE_USER = "user"
local TRUST_TRUSTED = "trusted"
local NO_MATCH = "no skills matched: "
local SEARCH_NOTE = "Loading by name uses the current catalog. Search again if skill files changed."
local SLOT_CAPABILITY = { capability = { "fs_read", "session_read", "session_write" } }
local BLANK_NAME_WARNING = "skill: ignoring record with blank name at "

M.PRESETS = PRESETS
M.SLOTS = { catalog = CATALOG_SLOT, render = RENDER_SLOT, select = SELECT_SLOT }

function M.validate_preset(value)
  for _, preset in ipairs(PRESETS) do
    if value == preset then
      return preset
    end
  end
  error("plugins.skill.router must be one of: " .. table.concat(PRESETS, ", ") .. " (got " .. tostring(value) .. ")", 0)
end

local function sorted_skills(skills)
  local list = {}
  for _, skill in pairs(skills or {}) do
    list[#list + 1] = skill
  end
  table.sort(list, function(a, b)
    return (type(a.name) == "string" and a.name or "") < (type(b.name) == "string" and b.name or "")
  end)
  return list
end

-- Converts discovered skill tables into the record shape `nigiri.skills`
-- takes. Missing content_hash is derived by the Rust API from these fields
-- and the full file/body source.
function M.records(skills)
  local records = {}
  for _, skill in ipairs(sorted_skills(skills)) do
    local name = skill.name
    if type(name) ~= "string" or name:match("^%s*$") then
      nigiri.log.warn(BLANK_NAME_WARNING .. tostring(skill.location or "unknown location"))
    else
      records[#records + 1] = {
        name = name,
        description = skill.description or "",
        body = skill.source or skill.content or "",
        tags = skill.tags or {},
        requires = skill.requires or {},
        scope = skill.scope or SCOPE_USER,
        location = skill.location or "",
        trust = skill.trust or TRUST_TRUSTED,
      }
    end
  end
  return records
end

local function render_skills(preset, skills, budget_chars)
  if preset == CATALOG then
    return helpers.build_skill_list(skills)
  end
  local opts = { preset = preset }
  if budget_chars ~= nil then
    opts.budget_chars = budget_chars
  end
  return nigiri.skills.render(M.records(skills), opts)
end

-- Declares the skill slots for the plugin and returns the active preset
-- helpers the tool uses at runtime.
function M.install(config)
  local preset = M.validate_preset(config.preset)
  local discover = config.discover
  local supports_query = preset ~= CATALOG

  local catalog_slot = nigiri.api.declare_slot(CATALOG_SLOT, function()
    return discover()
  end, SLOT_CAPABILITY)

  local render_slot = nigiri.api.declare_slot(RENDER_SLOT, function(skills, opts)
    skills = skills or discover()
    local active = (opts and opts.preset) or preset
    local budget = opts and opts.budget_chars
    return render_skills(active, skills, budget)
  end, SLOT_CAPABILITY)

  local select_slot = nigiri.api.declare_slot(SELECT_SLOT, function(skills, query, opts)
    skills = skills or discover()
    local api_opts = {
      preset = (opts and opts.preset) or preset,
      limit = opts and opts.limit,
      include_untrusted = opts and opts.include_untrusted,
    }
    return nigiri.skills.search(M.records(skills), query, api_opts)
  end, SLOT_CAPABILITY)

  local state = {
    preset = preset,
    supports_query = supports_query,
    catalog_slot = catalog_slot,
    render_slot = render_slot,
    select_slot = select_slot,
  }

  function state.boot_render(skills)
    return render_skills(preset, skills)
  end

  function state.search_output(skills, query, hits, rendered)
    if #hits == 0 then
      return NO_MATCH .. query .. (rendered or render_slot(skills))
    end
    local lines = {}
    for _, hit in ipairs(hits) do
      local skill = skills[hit.name]
      lines[#lines + 1] = "- " .. hit.name .. ": " .. ((skill and skill.description) or "")
    end
    lines[#lines + 1] = SEARCH_NOTE
    return table.concat(lines, "\n")
  end

  return state
end

return M
