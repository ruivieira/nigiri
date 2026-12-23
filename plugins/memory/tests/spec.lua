local h = require("memory_helpers")
local th = require("nigiri.test_helpers")

local case = th.case
local eq = th.eq

local fact = {
  id = "quiet-harbor",
  scope = "project",
  title = "Release branches",
  content = "bump\n  LOG_FORMAT_VERSION",
  tags = { "release", "git" },
  version = 2,
}

case("collapse_flattens_whitespace", function()
  eq(h.collapse("a\n  b\t c "), "a b c")
  eq(h.collapse(nil), "")
end)

case("format_fact_includes_id_scope_title_content_tags", function()
  eq(
    h.format_fact(fact),
    "[quiet-harbor] (project) Release branches: bump LOG_FORMAT_VERSION [release, git]"
  )
  eq(
    h.format_fact({ id = "a-b-c", scope = "user", title = "Prefs", content = "Python", tags = {} }),
    "[a-b-c] (user) Prefs: Python"
  )
end)

case("format_saved_reports_version_and_tags", function()
  eq(
    h.format_saved(fact),
    "saved [quiet-harbor] (project) Release branches [release, git] (v2)"
  )
  eq(
    h.format_saved({ id = "a-b-c", scope = "user", title = "Prefs", tags = {}, version = 1 }, "updated"),
    "updated [a-b-c] (user) Prefs (v1)"
  )
end)

case("format_list_groups_project_before_user_and_handles_empty", function()
  eq(h.format_list({}), "No memories found.")
  local text = h.format_list({
    { id = "a-b-c", scope = "user", title = "Prefs", content = "Python", tags = {} },
    fact,
  })
  local project_pos = text:find("project (1):", 1, true)
  local user_pos = text:find("user (1):", 1, true)
  assert(project_pos and user_pos and project_pos < user_pos, text)
  assert(text:find("  - [quiet-harbor]", 1, true), text)
  assert(text:find("  - [a-b-c]", 1, true), text)
end)

case("format_facts_heading_and_empty", function()
  eq(h.format_facts({}), "No memories found.")
  eq(h.format_facts({}, "Matches:"), "Matches:\nNo memories found.")
  local text = h.format_facts({ fact }, "Matches:")
  eq(text, "Matches:\n- [quiet-harbor] (project) Release branches: bump LOG_FORMAT_VERSION [release, git]")
end)

case("format_deleted_reports_both_outcomes", function()
  eq(h.format_deleted("quiet-harbor", true), "deleted [quiet-harbor]")
  eq(h.format_deleted("quiet-harbor", false), "no memory with id [quiet-harbor]")
end)

case("normalize_input_coerces_string_tags_and_scope", function()
  local input = h.normalize_input({ command = "search", tags = "auth", scope = "USER" })
  eq(input.tags[1], "auth")
  eq(input.scope, "user")
end)

case("validate_input_accepts_valid_commands", function()
  local ok = {
    { command = "list" },
    { command = "list", scope = "user" },
    { command = "search", query = "release" },
    { command = "add", title = "T", content = "C" },
    { command = "update", id = "a-b-c", content = "C" },
    { command = "delete", id = "a-b-c" },
  }
  for i, input in ipairs(ok) do
    eq(h.validate_input(input), nil, "ok input #" .. i)
  end
end)

case("validate_input_rejects_bad_commands_and_fields", function()
  local bad = {
    { { command = "find" }, "unknown command" },
    { { command = "add" }, "title" },
    { { command = "add", title = "T" }, "content" },
    { { command = "update" }, "id" },
    { { command = "update", id = "a-b-c" }, "one of title, content or tags" },
    { { command = "delete" }, "id" },
    { { command = "search" }, "query" },
    { { command = "search", query = "x", tags = "oops" }, "tags" },
    { { command = "list", scope = "global" }, "scope" },
  }
  for _, pair in ipairs(bad) do
    local err = h.validate_input(pair[1])
    assert(err and err:find(pair[2], 1, true), "expected '" .. pair[2] .. "', got: " .. tostring(err))
  end
end)

case("detail_parts_ends_with_scope", function()
  local parts = h.detail_parts(fact)
  eq(parts[1][1], "release, git")
  eq(parts[1].elastic, true)
  eq(parts[2][1], " · project")
  eq(parts[2][2], "dim")

  local bare = h.detail_parts({ id = "a-b-c", scope = "user", tags = {} })
  eq(bare[1][1], "a-b-c")
end)

case("fact_header_includes_id_scope_version_and_tags", function()
  local lines = h.fact_header(fact)
  eq(lines[1][1][1], "[quiet-harbor]")
  eq(lines[1][2][1], "  project")
  eq(lines[1][3][1], "  v2")
  eq(lines[2][1][1], "tags: release, git")

  local bare = h.fact_header({ id = "a-b-c", scope = "user", tags = {} })
  eq(#bare, 1)
  eq(bare[1][3], nil)
end)

th.report()
