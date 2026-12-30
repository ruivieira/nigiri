local helpers = require("zfork_helpers")
local th = require("nigiri.test_helpers")

local case = th.case
local eq = th.eq

local ID = "2c3f4c9e"
local CWD = "/home/u/project"
local TITLE = "refactor the lexer"
local EXE = "/home/u/build/target/debug/nigiri"
local FALLBACK = "nigiri"

local function session()
  return { id = ID, cwd = CWD, title = TITLE }
end

local function expected_argv(exe, name)
  return {
    "zellij",
    "action",
    "new-pane",
    "--name",
    name,
    "--cwd",
    CWD,
    "--",
    exe,
    "--fork-session",
    "-r",
    ID,
  }
end

local function eq_argv(actual, expected)
  eq(#actual, #expected)
  for i, arg in ipairs(expected) do
    eq(actual[i], arg, "argv[" .. i .. "]")
  end
end

local function live_entry(id, resumable, focused)
  return { id = id, resumable = resumable, focused = focused }
end

case("build_argv_opens_a_pane_named_after_the_session", function()
  eq_argv(helpers.build_argv(session(), EXE), expected_argv(EXE, "fork: " .. TITLE))
end)

case("build_argv_runs_the_nigiri_on_the_path_when_proc_is_absent", function()
  eq_argv(helpers.build_argv(session(), nil), expected_argv(FALLBACK, "fork: " .. TITLE))
end)

case("build_argv_names_an_untitled_session_after_the_binary", function()
  local untitled = session()
  untitled.title = nil
  eq_argv(helpers.build_argv(untitled, EXE), expected_argv(EXE, "fork: " .. FALLBACK))
end)

case("nothing_to_copy_checks_the_captured_session_not_the_focus", function()
  local other = "5d7e8f90"
  eq(helpers.nothing_to_copy({ live_entry(ID, true, false), live_entry(other, false, true) }, ID), false)
  eq(helpers.nothing_to_copy({ live_entry(ID, false, false), live_entry(other, true, true) }, ID), true)
end)

case("nothing_to_copy_ignores_a_missing_live_entry", function()
  eq(helpers.nothing_to_copy(nil, ID), false)
  eq(helpers.nothing_to_copy({ live_entry("5d7e8f90", false, true) }, ID), false)
end)

th.report()
