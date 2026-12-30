-- Pure pieces of /zfork, split out for the spec: the argv that opens the
-- zellij pane with the fork in it, and the pane name for the tab bar.

local M = {}

local FALLBACK_EXE = "nigiri"
local NAME_PREFIX = "fork: "

-- /zfork runs the nigiri that is running the command, so a dev build forks
-- with itself rather than the copy on the PATH. `/proc/self/exe` resolves to
-- it on Linux; where /proc is absent the PATH nigiri runs instead.
M.PROC_EXE = "/proc/self/exe"

function M.pane_name(title)
  return NAME_PREFIX .. (title or FALLBACK_EXE)
end

-- Whether the live list says {id} has no transcript to copy. Matched by id
-- because focus can move between `session.read` and `session.live`.
function M.nothing_to_copy(live, id)
  if not live then
    return false
  end
  for _, entry in ipairs(live) do
    if entry.id == id then
      return entry.resumable == false
    end
  end
  return false
end

function M.build_argv(session, exe)
  return {
    "zellij",
    "action",
    "new-pane",
    "--name",
    M.pane_name(session.title),
    "--cwd",
    session.cwd,
    "--",
    exe or FALLBACK_EXE,
    "--fork-session",
    "-r",
    session.id,
  }
end

return M
