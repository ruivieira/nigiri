local M = {}

M.COMMANDS = { "list", "search", "add", "update", "delete" }

local VALID = {}
for _, command in ipairs(M.COMMANDS) do
  VALID[command] = true
end

function M.collapse(text)
  return (tostring(text or ""):gsub("%s+", " "):gsub("^%s+", ""):gsub("%s+$", ""))
end

local function tag_suffix(fact)
  if fact.tags and #fact.tags > 0 then
    return " [" .. table.concat(fact.tags, ", ") .. "]"
  end
  return ""
end

function M.format_fact(fact)
  return string.format(
    "[%s] (%s) %s: %s%s",
    fact.id,
    fact.scope,
    fact.title,
    M.collapse(fact.content),
    tag_suffix(fact)
  )
end

function M.format_saved(fact, verb)
  return string.format(
    "%s [%s] (%s) %s%s (v%d)",
    verb or "saved",
    fact.id,
    fact.scope,
    fact.title,
    tag_suffix(fact),
    fact.version or 1
  )
end

function M.format_facts(facts, heading)
  if not facts or #facts == 0 then
    return heading and (heading .. "\nNo memories found.") or "No memories found."
  end
  local lines = {}
  if heading then
    lines[#lines + 1] = heading
  end
  for _, fact in ipairs(facts) do
    lines[#lines + 1] = "- " .. M.format_fact(fact)
  end
  return table.concat(lines, "\n")
end

function M.format_list(facts)
  if not facts or #facts == 0 then
    return "No memories found."
  end
  local groups = { project = {}, user = {} }
  for _, fact in ipairs(facts) do
    local group = groups[fact.scope]
    if group then
      group[#group + 1] = fact
    end
  end
  local lines = {}
  for _, scope in ipairs({ "project", "user" }) do
    local group = groups[scope]
    if #group > 0 then
      lines[#lines + 1] = scope .. " (" .. #group .. "):"
      for _, fact in ipairs(group) do
        lines[#lines + 1] = "  - " .. M.format_fact(fact)
      end
    end
  end
  return table.concat(lines, "\n")
end

function M.format_deleted(id, deleted)
  if deleted then
    return "deleted [" .. id .. "]"
  end
  return "no memory with id [" .. id .. "]"
end

function M.detail_parts(fact)
  local tags = fact.tags and #fact.tags > 0 and table.concat(fact.tags, ", ") or fact.id
  return {
    { tags, "keybind_section", elastic = true },
    { " · " .. fact.scope, "dim" },
  }
end

function M.fact_header(fact)
  local meta = {
    { "[" .. fact.id .. "]", "keybind_section" },
    { "  " .. (fact.scope or "project"), "dim" },
  }
  if fact.version then
    meta[#meta + 1] = { "  v" .. fact.version, "dim" }
  end
  local lines = { meta }
  if fact.tags and #fact.tags > 0 then
    lines[2] = { { "tags: " .. table.concat(fact.tags, ", "), "dim" } }
  end
  return lines
end

function M.normalize_input(input)
  if type(input.tags) == "string" then
    input.tags = { input.tags }
  end
  if type(input.scope) == "string" then
    input.scope = input.scope:lower()
  end
  return input
end

function M.validate_input(input)
  local command = input.command
  if not VALID[command] then
    return "unknown command '" .. tostring(command) .. "'. Valid commands: " .. table.concat(M.COMMANDS, ", ")
  end
  if input.tags ~= nil and type(input.tags) ~= "table" then
    return "'tags' must be an array"
  end
  if input.scope ~= nil and input.scope ~= "user" and input.scope ~= "project" then
    return "unknown scope '" .. tostring(input.scope) .. "'. Valid scopes: user, project"
  end
  if command == "add" then
    if not input.title or input.title == "" then
      return "'title' is required for add"
    end
    if not input.content or input.content == "" then
      return "'content' is required for add"
    end
  elseif command == "update" then
    if not input.id or input.id == "" then
      return "'id' is required for update"
    end
    if input.title == nil and input.content == nil and input.tags == nil then
      return "update needs one of title, content or tags"
    end
  elseif command == "delete" then
    if not input.id or input.id == "" then
      return "'id' is required for delete"
    end
  elseif command == "search" then
    if not input.query or input.query == "" then
      return "'query' is required for search"
    end
  end
  return nil
end

return M
