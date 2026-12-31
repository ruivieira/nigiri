-- Path-scoped mentions: splitting the typed path into a directory prefix and
-- the name being completed, resolving that directory, and ranking its
-- immediate entries.

local Paths = {}

-- Whether {query} asks for one directory instead of the whole-tree search.
-- A leading `~/`, `./`, `../` or `/` names a directory, as does a trailing `/`.
-- A bare relative path such as `src/ma` keeps the index search it had before.
local function scoped(query)
  if query == "~" or query:sub(1, 2) == "~/" then
    return true
  end
  if query:sub(1, 2) == "./" or query:sub(1, 3) == "../" then
    return true
  end
  if query:sub(1, 1) == "/" then
    return true
  end
  return query:sub(-1) == "/"
end

-- The directory prefix and the last segment of {query}, or nil when the query
-- is a whole-tree search.
function Paths.split(query)
  if type(query) ~= "string" or query == "" or not scoped(query) then
    return nil
  end
  if query == "~" then
    return { display = "~/", name = "" }
  end
  local display, name = query:match("^(.*/)([^/]*)$")
  if not display then
    return nil
  end
  return { display = display, name = name }
end

-- The directory the scope names, from the session's working tree, the user's
-- home or the filesystem root. Dots and parents stay as typed, so the
-- filesystem resolves them.
function Paths.resolve(scope, cwd, home)
  local display = scope.display
  if display:sub(1, 2) == "~/" then
    if not home then
      return nil
    end
    return home .. "/" .. display:sub(3)
  end
  if display:sub(1, 1) == "/" then
    return display
  end
  if not cwd then
    return nil
  end
  return cwd .. "/" .. display
end

local function sorted_entries(entries)
  local out = {}
  for _, entry in ipairs(entries or {}) do
    local name, kind = entry[1], entry[2]
    if name == nil then
      name, kind = entry.name, entry.type
    end
    if type(name) == "string" and name ~= ".git" then
      local is_dir = kind == "directory"
      out[#out + 1] = {
        name = is_dir and name .. "/" or name,
        is_dir = is_dir,
      }
    end
  end
  table.sort(out, function(a, b)
    if a.is_dir ~= b.is_dir then
      return a.is_dir
    end
    return a.name < b.name
  end)
  return out
end

-- Rows for the immediate entries of the scope's directory, shaped for
-- `Sources.file_rows`. Directories carry a trailing `/` and sort before files.
-- An empty last segment lists everything, and a non-empty one ranks the
-- candidates with the last segment, shifting highlights past the prefix.
function Paths.rows(scope, entries, limit)
  local sorted = sorted_entries(entries)
  local display = scope.display
  local offset = #display
  local rows = {}
  if scope.name == "" then
    local count = #sorted
    if limit then
      count = math.min(count, limit)
    end
    for i = 1, count do
      local entry = sorted[i]
      rows[i] = {
        path = display .. entry.name,
        highlights = {},
        is_dir = entry.is_dir,
      }
    end
    return rows
  end

  local candidates = {}
  for i, entry in ipairs(sorted) do
    candidates[i] = entry.name
  end
  local found = nigiri.text.fuzzy_list(scope.name, candidates, { limit = limit, highlights = true })
  for i, match in ipairs(found) do
    local entry = sorted[match.index]
    local highlights = {}
    for j, range in ipairs(match.highlights or {}) do
      highlights[j] = { range[1] + offset, range[2] + offset }
    end
    rows[i] = {
      path = display .. match.text,
      highlights = highlights,
      is_dir = entry and entry.is_dir or false,
    }
  end
  return rows
end

return Paths
