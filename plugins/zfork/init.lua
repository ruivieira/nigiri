-- /zfork: `/fork` in a new zellij pane. The copy runs as its own nigiri
-- process next to this one, so both conversations stay on screen at once,
-- and it starts in the session's working directory. It forks from the stored
-- transcript, so every turn that completed is in the copy; a turn still
-- running when the pane opens is not.

local helpers = require("zfork_helpers")

local NOT_IN_ZELLIJ = "Not inside a zellij session"
local NO_SESSION = "No session to fork"
local NOTHING_TO_FORK = "Nothing to fork, the copy would be empty"

nigiri.api.register_command({
  name = "/zfork",
  description = "Fork the focused session into a new zellij pane",
  handler = function()
    if not nigiri.uv.os_getenv("ZELLIJ") then
      nigiri.ui.flash(NOT_IN_ZELLIJ)
      return
    end
    local session, err = nigiri.session.read()
    if not session then
      nigiri.ui.flash(err or NO_SESSION)
      return
    end
    local live, _live_err = nigiri.session.live()
    if live then
      for _, entry in ipairs(live) do
        if entry.focused and entry.resumable == false then
          nigiri.ui.flash(NOTHING_TO_FORK)
          return
        end
      end
    end
    -- Off Linux there is no /proc, and realpath says so; the PATH nigiri
    -- takes over.
    local exe, _exe_err = nigiri.fs.realpath(helpers.PROC_EXE)
    local stderr = {}
    local job, start_err = nigiri.fn.jobstart(helpers.build_argv(session, exe), {
      scope = "plugin",
      on_stderr = function(_, line)
        stderr[#stderr + 1] = line
      end,
      on_exit = function(_, code)
        if code ~= 0 then
          nigiri.ui.flash("zellij: " .. (stderr[#stderr] or ("exit code " .. code)))
        end
      end,
    })
    if not job then
      nigiri.ui.flash(start_err)
    end
  end,
})
