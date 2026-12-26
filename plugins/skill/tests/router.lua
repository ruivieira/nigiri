local router = require("router")
local helpers = require("skill_helpers")

local SKILLS = {
  zeta = {
    name = "zeta",
    description = "Z skill",
    content = "Z body",
    source = "---\nname: zeta\n---\nZ body",
    scope = "builtin",
    trust = "trusted",
    tags = {},
    requires = {},
    location = "builtin:zeta",
  },
  alpha = {
    name = "alpha",
    description = "Cut a tagged release",
    content = "Alpha body",
    source = "---\nname: alpha\ndescription: Cut a tagged release\n---\nAlpha body",
    scope = "project",
    trust = "untrusted",
    tags = { "git", "release" },
    requires = { "zeta" },
    location = ".nigiri/skills/alpha/SKILL.md",
  },
}

local QUERY = "tagged release"
local MISS_QUERY = "zzzz"
local UNKNOWN = "graph"
local SEARCH_NOTE = "Loading by name uses the current catalog. Search again if skill files changed."
local SLOT_NAMES = { router.SLOTS.catalog, router.SLOTS.render, router.SLOTS.select }
local SLOT_PERMISSIONS = { "fs_read", "session_read", "session_write" }

local failures = {}

local function case(name, fn)
  local ok, err = pcall(fn)
  if not ok then
    table.insert(failures, name .. ": " .. tostring(err))
  end
end

local function eq(actual, expected, msg)
  if actual ~= expected then
    error((msg or "") .. "\nexpected: " .. tostring(expected) .. "\n  actual: " .. tostring(actual))
  end
end

local function has(text, part, msg)
  if not text:find(part, 1, true) then
    error((msg or "") .. "\nexpected to contain: " .. tostring(part) .. "\n  actual: " .. tostring(text))
  end
end

case("validate_preset_accepts_known_and_rejects_unknown", function()
  for _, preset in ipairs(router.PRESETS) do
    eq(router.validate_preset(preset), preset)
  end
  local ok, err = pcall(router.validate_preset, UNKNOWN)
  eq(ok, false)
  has(tostring(err), "must be one of")
end)

case("records_convert_discovered_skills_sorted", function()
  local records = router.records(SKILLS)
  eq(#records, 2)
  eq(records[1].name, "alpha")
  eq(records[1].description, "Cut a tagged release")
  eq(records[1].body, SKILLS.alpha.source)
  eq(records[1].scope, "project")
  eq(records[1].trust, "untrusted")
  eq(records[1].location, SKILLS.alpha.location)
  eq(#records[1].tags, 2)
  eq(records[1].tags[1], "git")
  eq(records[1].requires[1], "zeta")
  eq(records[2].name, "zeta")
  eq(records[2].scope, "builtin")
  eq(records[2].trust, "trusted")
end)

case("records_skip_blank_names", function()
  local skills = {
    empty = {
      name = "",
      description = "Empty",
      content = "Empty body",
      source = "Empty body",
      location = ".agents/skills/empty/SKILL.md",
    },
    spaces = {
      name = "   ",
      description = "Spaces",
      content = "Spaces body",
      source = "Spaces body",
      location = ".agents/skills/spaces/SKILL.md",
    },
    valid = {
      name = "valid",
      description = "Valid skill",
      content = "Valid body",
      source = "Valid body",
      location = ".agents/skills/valid/SKILL.md",
    },
  }
  local records = router.records(skills)
  eq(#records, 1)
  eq(records[1].name, "valid")
end)

case("catalog_render_matches_build_skill_list_bytes", function()
  local expected = helpers.build_skill_list(SKILLS)
  local rendered = nigiri.skills.render(router.records(SKILLS), { preset = "catalog" })
  eq(rendered, expected)
end)

case("on_demand_and_lexical_render_presets", function()
  local records = router.records(SKILLS)
  local on_demand = nigiri.skills.render(records, { preset = "on_demand" })
  has(on_demand, "- alpha [git, release]")
  has(on_demand, "Use the skill tool with a query to search")
  eq(on_demand:find("Cut a tagged release", 1, true), nil)
  local lexical = nigiri.skills.render(records, { preset = "lexical" })
  has(lexical, "- alpha: Cut a tagged release")
  has(lexical, "- zeta: Z skill")
end)

local state = router.install({
  preset = "on_demand",
  discover = function()
    return SKILLS
  end,
})

case("slots_report_layer_permissions", function()
  local slots = nigiri.api.get_slots()
  for _, slot in ipairs(SLOT_NAMES) do
    local info = slots[slot]
    assert(info, "missing slot " .. slot)
    eq(#info.capability, #SLOT_PERMISSIONS)
    for i, permission in ipairs(SLOT_PERMISSIONS) do
      eq(info.capability[i], permission)
    end
  end
end)

case("boot_render_uses_active_preset", function()
  eq(state.preset, "on_demand")
  eq(state.supports_query, true)
  local rendered = state.boot_render(SKILLS)
  has(rendered, "<available_skills>")
  has(rendered, "- alpha [git, release]")
end)

case("render_slot_default_matches_boot_render", function()
  eq(state.render_slot(SKILLS), state.boot_render(SKILLS))
  local catalog = state.render_slot(SKILLS, { preset = "catalog" })
  eq(catalog, helpers.build_skill_list(SKILLS))
end)

case("select_slot_default_searches_records", function()
  local hits = state.select_slot(SKILLS, QUERY)
  eq(hits[1].name, "alpha")
  eq(type(hits[1].score), "number")
  eq(type(hits[1].matched_fields), "table")
end)

case("search_output_lists_description_and_no_match_catalog", function()
  local hits = state.select_slot(SKILLS, QUERY)
  eq(state.search_output(SKILLS, QUERY, hits), "- alpha: Cut a tagged release\n" .. SEARCH_NOTE)
  local missing = state.search_output(SKILLS, MISS_QUERY, {})
  has(missing, "no skills matched: " .. MISS_QUERY)
  has(missing, "- alpha [git, release]")
end)

if #failures > 0 then
  error(#failures .. " case(s) failed:\n\n" .. table.concat(failures, "\n\n"))
end
