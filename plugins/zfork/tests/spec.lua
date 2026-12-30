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

local function command_line(exe, name)
  return table.concat({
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
  }, " ")
end

case("build_argv_opens_a_pane_named_after_the_session", function()
  eq(table.concat(helpers.build_argv(session(), EXE), " "), command_line(EXE, "fork: " .. TITLE))
end)

case("build_argv_runs_the_nigiri_on_the_path_when_proc_is_absent", function()
  eq(table.concat(helpers.build_argv(session(), nil), " "), command_line(FALLBACK, "fork: " .. TITLE))
end)

case("build_argv_names_an_untitled_session_after_the_binary", function()
  local untitled = session()
  untitled.title = nil
  eq(table.concat(helpers.build_argv(untitled, EXE), " "), command_line(EXE, "fork: " .. FALLBACK))
end)

th.report()
