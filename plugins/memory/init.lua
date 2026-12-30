local ToolView = require("@nigiri/tool_view")
local helpers = require("memory_helpers")
local ListPicker = require("@nigiri/list_picker")
local Toast = require("@nigiri/toast")

local DEFAULT_OUTPUT_LINES = 5
local DETAIL_WIDTH = "80%"
local DETAIL_HEIGHT = "80%"
local DETAIL_FOOTER = {
  { "↑↓", "scroll" },
  { "PgUp/PgDn", "page" },
  { "Esc", "close" },
}
local SCROLL_KEYS = {
  ["<Down>"] = { "line", 1 },
  ["j"] = { "line", 1 },
  ["<Up>"] = { "line", -1 },
  ["k"] = { "line", -1 },
  ["<PageDown>"] = { "page", 1 },
  ["<C-d>"] = { "page", 1 },
  ["<PageUp>"] = { "page", -1 },
  ["<C-u>"] = { "page", -1 },
  ["g"] = { "start" },
  ["<Home>"] = { "start" },
  ["G"] = { "end" },
  ["<End>"] = { "end" },
}
local REVIEW_TRANSCRIPT_MESSAGES = 60
local REVIEW_SYSTEM = [[You review a conversation and update durable memory.
Use only the memory tool. Save durable facts that apply to future sessions: who the user is, project conventions, gotchas, and decisions.
Search before adding. Prefer updating a near-duplicate by id over adding a new fact.
Project gotchas and conventions go to scope `project`. User preferences and identity go to scope `user`.
Delete facts the conversation proved wrong or obsolete. Do nothing when nothing qualifies.
Do not save secrets, ephemeral details, or anything the memory already says.]]

local function notify(msg)
  Toast.show(msg, { title = "memory" })
end

local function render_body(text, ctx)
  local buf = nigiri.ui.buf()
  local tol = ctx and ctx:tool_output_lines()
  local view = ToolView.new(buf, {
    max_lines = (tol and tol.write) or DEFAULT_OUTPUT_LINES,
    keep = "head",
  })
  buf:on("click", function()
    view:toggle()
  end)
  if not view:set_highlight(text, "md") then
    view:append_text(text)
  end
  view:finish()
  return buf
end

local function dispatch(input)
  local command = input.command
  if command == "list" then
    return nigiri.memory.list({ scope = input.scope })
  elseif command == "search" then
    return nigiri.memory.search(input.query, {
      scope = input.scope,
      tags = input.tags,
      limit = input.limit,
    })
  elseif command == "add" then
    return nigiri.memory.add({
      title = input.title,
      content = input.content,
      tags = input.tags,
      scope = input.scope or "project",
      source = input._source,
    })
  elseif command == "update" then
    return nigiri.memory.update({
      id = input.id,
      title = input.title,
      content = input.content,
      tags = input.tags,
      source = input._source,
    })
  elseif command == "delete" then
    return nigiri.memory.delete(input.id)
  end
end

local function format_result(command, input, result)
  if command == "list" then
    return helpers.format_list(result)
  elseif command == "search" then
    return helpers.format_facts(result, 'Matches for "' .. input.query .. '":')
  elseif command == "add" then
    return helpers.format_saved(result, "saved")
  elseif command == "update" then
    return helpers.format_saved(result, "updated")
  elseif command == "delete" then
    return helpers.format_deleted(input.id, result)
  end
end

local function run(input, ctx, source_override)
  helpers.normalize_input(input)
  local verr = helpers.validate_input(input)
  if verr then
    return { llm_output = "error: " .. verr, is_error = true }
  end
  if source_override then
    input._source = source_override
  end
  local result, err = dispatch(input)
  if err then
    return { llm_output = "error: " .. tostring(err), is_error = true }
  end
  local text = format_result(input.command, input, result)
  if ctx then
    return { llm_output = text, body = render_body(text, ctx) }
  end
  return { llm_output = text }
end

local function config()
  return nigiri.memory.config()
end

nigiri.api.register_prompt_hint({
  prompt = "system",
  slot = "after_instructions",
  content = function()
    local cfg = config()
    if not cfg.enabled then
      return nil
    end
    local block, err = nigiri.memory.recall()
    if err then
      nigiri.log.warn("memory: recall failed: " .. tostring(err))
      return nil
    end
    if not block or block == "" then
      return nil
    end
    return "\n\n" .. block .. "\n"
  end,
})

nigiri.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Save durable facts that apply to every session to **memory**. Search before adding; project gotchas go to project scope, user preferences to user scope.",
})

local schema = {
  type = "object",
  properties = {
    {
      name = "command",
      type = "string",
      enum = helpers.COMMANDS,
      description = "- `list`: facts with ids, titles, and bodies for consolidation; optional `scope`.\n"
        .. "- `search`: ranked search over titles, bodies, and tags; needs `query`, optional `scope`, `tags`, `limit`.\n"
        .. "- `add`: create a fact with `title` and `content`; optional `tags`, `scope` (default project).\n"
        .. "- `update`: change a fact by `id`; pass any of `title`, `content`, `tags`.\n"
        .. "- `delete`: remove a fact by `id`.",
    },
    {
      name = "id",
      type = "string",
      description = "Fact id from `list`, `search`, or the system prompt, e.g. quiet-harbor.",
    },
    { name = "query", type = "string", description = "Search terms for `search`." },
    {
      name = "title",
      type = "string",
      description = "Short fact title for `add`, or a replacement title for `update`.",
    },
    {
      name = "content",
      type = "string",
      description = "Fact body. Keep it concise: one durable fact per entry.",
    },
    {
      name = "tags",
      type = "array",
      items = { type = "string" },
      description = "snake_case tags for `add`/`update`, or a filter for `search`.",
    },
    {
      name = "scope",
      type = "string",
      enum = { "project", "user" },
      description = "`project` (default) for this codebase, `user` for who the user is across projects.",
    },
    { name = "limit", type = "integer", description = "Maximum results for `search` (default 10)." },
  },
  required = { "command" },
}

nigiri.api.register_tool({
  name = "memory",
  description = "Durable facts that persist across sessions: who the user is, project conventions, gotchas, and decisions.\n\n"
    .. "- Search first to avoid duplicates; update near-duplicates by `id` instead of adding.\n"
    .. "- Save facts that apply to every session. Skip trivia, secrets, and ephemeral details.\n"
    .. "- Project gotchas and conventions go to scope `project` (the default). User preferences go to scope `user`.\n"
    .. "- Facts are injected into the system prompt at the start of each session. Keep them concise and current.\n"
    .. "- When a scope is full, the error echoes its current facts: consolidate with `update` or `delete`, then retry.",
  schema = schema,
  header = function(input)
    local parts = { input.command or "" }
    if input.id then
      parts[#parts + 1] = input.id
    elseif input.query then
      parts[#parts + 1] = input.query
    elseif input.title then
      parts[#parts + 1] = input.title
    end
    return table.concat(parts, " ")
  end,
  restore = function(input, output, _is_error, ctx)
    return render_body(input.content or output or input.title or "memory", ctx)
  end,
  handler = function(input, ctx)
    local res = run(input, ctx, nil)
    if res.is_error then
      return { llm_output = res.llm_output, is_error = true }
    end
    return res
  end,
})

local function build_detail_lines(fact, width)
  local lines = helpers.fact_header(fact)
  lines[#lines + 1] = {}
  local content = fact.content or ""
  if content == "" then
    lines[#lines + 1] = { { "(empty)", "dim" } }
    return lines
  end
  for _, line in ipairs(nigiri.ui.markdown(content, math.max(width, 1))) do
    lines[#lines + 1] = line
  end
  return lines
end

local function open_fact(fact)
  local buf = nigiri.ui.buf()
  local win = nigiri.ui.open_win(buf, {
    title = " " .. helpers.collapse(fact.title) .. " ",
    width = DETAIL_WIDTH,
    height = DETAIL_HEIGHT,
    border = "rounded",
    focus = true,
    footer = DETAIL_FOOTER,
  })
  local lines = build_detail_lines(fact, win.width)
  local viewport = math.max(win.height, 1)
  local max_top = math.max(#lines - viewport + 1, 1)
  local top = 1

  local function clamp_top()
    top = math.max(math.min(top, max_top), 1)
  end

  local function draw()
    local visible = {}
    for i = top, math.min(top + viewport - 1, #lines) do
      visible[#visible + 1] = lines[i]
    end
    buf:set_lines(visible)
  end

  local function scroll(action, amount)
    if action == "start" then
      top = 1
    elseif action == "end" then
      top = max_top
    elseif action == "page" then
      top = top + amount * math.max(viewport - 1, 1)
    else
      top = top + amount
    end
    clamp_top()
    draw()
  end

  draw()
  while true do
    local ev = win:recv()
    if not ev or ev.type == "close" then
      break
    elseif ev.type == "key" then
      local key = ev.key
      if key == "<Esc>" or key == "q" or key == "<CR>" then
        break
      end
      local action = SCROLL_KEYS[key]
      if action then
        scroll(action[1], action[2])
      end
    elseif ev.type == "resize" then
      lines = build_detail_lines(fact, ev.width)
      viewport = math.max(ev.height, 1)
      max_top = math.max(#lines - viewport + 1, 1)
      clamp_top()
      draw()
    end
  end
  win:close()
end

local function picker_rows()
  local facts, err = nigiri.memory.list({})
  if err then
    notify("Cannot list memories: " .. tostring(err))
    return {}
  end
  local items = {}
  for _, fact in ipairs(facts) do
    items[#items + 1] = {
      label = fact.title,
      detail = helpers.detail_parts(fact),
      id = fact.id,
      fact = fact,
    }
  end
  return items
end

nigiri.api.register_command({
  name = "/memory",
  description = "View and delete durable memory facts",
  handler = function()
    local items = picker_rows()
    if #items == 0 then
      nigiri.ui.flash("No memories yet")
      return
    end
    local last_cursor = 1
    while true do
      local event = ListPicker.open(items, {
        title = " Memory Facts ",
        cursor = last_cursor,
        key = function(item)
          return item.id
        end,
        footer = {
          { "Enter", "view" },
          { "Ctrl+D", "delete" },
        },
      })
      if event.type == "close" then
        break
      end
      if event.index then
        last_cursor = event.index
      end
      if event.type == "choice" then
        open_fact(event.item.fact)
      elseif event.type == "delete" then
        local deleted, err = nigiri.memory.delete(event.item.id)
        if err then
          notify("Delete failed: " .. tostring(err))
        elseif deleted then
          notify("Deleted [" .. event.item.id .. "]")
          items = picker_rows()
          if #items == 0 then
            break
          end
        end
      else
        break
      end
    end
  end,
})

local function build_transcript(session_id, max_chars)
  local messages, err = nigiri.session.messages({ session = session_id, last = REVIEW_TRANSCRIPT_MESSAGES })
  if not messages then
    return nil, err
  end
  local lines = {}
  for _, message in ipairs(messages) do
    local parts = {}
    for _, block in ipairs(message.content or {}) do
      if block.type == "text" and block.text then
        parts[#parts + 1] = block.text
      elseif block.type == "tool_use" and block.name then
        parts[#parts + 1] = "[tool " .. block.name .. "]"
      end
    end
    if #parts > 0 then
      lines[#lines + 1] = (message.role or "message") .. ": " .. table.concat(parts, "\n")
    end
  end
  local text = table.concat(lines, "\n\n")
  if #text > max_chars then
    text = text:sub(#text - max_chars + 1)
  end
  return text
end

local function review_prompt(session_id, cfg)
  local recall, recall_err = nigiri.memory.recall()
  if recall_err then
    return nil, recall_err
  end
  local transcript, transcript_err = build_transcript(session_id, cfg.review.max_chars)
  if not transcript then
    return nil, transcript_err
  end
  return table.concat({
    "Review the conversation below and update durable memory using the memory tool.",
    "",
    "Current memory:",
    recall ~= "" and recall or "(empty)",
    "",
    "Recent conversation:",
    transcript,
  }, "\n")
end

local function review_tool()
  return {
    description = "Add, update, search, list, or delete durable memory facts. Every write is recorded with source=review.",
    input_schema = schema,
    handler = function(input)
      local res = run(input, nil, "review")
      if res.is_error then
        return nil, res.llm_output
      end
      return res.llm_output
    end,
  }
end

local function run_review(session_id, cfg)
  local prompt, prompt_err = review_prompt(session_id, cfg)
  if not prompt then
    nigiri.log.warn("memory review: " .. tostring(prompt_err))
    return
  end
  local spec = cfg.review.model
  if not spec or spec == "" then
    local weak, tier_err = nigiri.model.tier("weak")
    if weak then
      spec = weak.spec
    elseif tier_err then
      nigiri.log.warn("memory review: cannot resolve weak tier: " .. tostring(tier_err))
    end
  end
  local session, open_err = nigiri.agent.session({
    session = session_id,
    scope = "task",
    model_spec = spec ~= "" and spec or nil,
    system = REVIEW_SYSTEM,
    local_tools = { memory = review_tool() },
    name = "memory review",
  })
  if not session then
    nigiri.log.warn("memory review: " .. tostring(open_err))
    return
  end
  local _, prompt_err2 = session:prompt(prompt)
  session:close()
  if prompt_err2 then
    nigiri.log.warn("memory review prompt failed: " .. tostring(prompt_err2))
  end
end

local turn_counts = {}
local reviewed = {}

local function forget_session(session_id)
  if session_id then
    turn_counts[session_id] = nil
    reviewed[session_id] = nil
  end
end

nigiri.api.create_autocmd("TurnEnd", {
  callback = function(ev)
    local cfg = config()
    if not cfg.enabled or not cfg.review.enabled then
      return
    end
    local session_id = ev.data and ev.data.session_id
    if not session_id or reviewed[session_id] then
      return
    end
    turn_counts[session_id] = (turn_counts[session_id] or 0) + 1
    if turn_counts[session_id] < cfg.review.interval then
      return
    end
    reviewed[session_id] = true
    nigiri.async.spawn(function()
      run_review(session_id, cfg)
    end)
  end,
})

nigiri.api.create_autocmd({ "SessionEnd", "SessionReset" }, {
  callback = function(ev)
    forget_session(ev.data and ev.data.session_id)
  end,
})
