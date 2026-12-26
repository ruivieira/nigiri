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

local _tmpdir_counter = 0
local function mktmpdir()
  _tmpdir_counter = _tmpdir_counter + 1
  local name = "/tmp/nigiri_write_spec_" .. tostring(os.time()) .. "_" .. _tmpdir_counter
  nigiri.fs.mkdir(name)
  return name
end

local function rmtree(dir)
  nigiri.fs.rm(dir, { recursive = true })
end

case("write_new_file_succeeds", function()
  local tmpdir = mktmpdir()
  local path = nigiri.fs.joinpath(tmpdir, "hello.txt")
  nigiri.fs.write(path, "hello world")
  local content = nigiri.fs.read(path)
  eq(content, "hello world", "round-trip content mismatch")
  rmtree(tmpdir)
end)

case("write_creates_parent_directories", function()
  local tmpdir = mktmpdir()
  local path = nigiri.fs.joinpath(tmpdir, "a/b/c/deep.txt")
  local parent = nigiri.fs.dirname(path)
  nigiri.fs.mkdir(parent, { parents = true })
  nigiri.fs.write(path, "nested")
  local content = nigiri.fs.read(path)
  eq(content, "nested", "nested file content mismatch")
  rmtree(tmpdir)
end)

case("write_overwrites_existing_file", function()
  local tmpdir = mktmpdir()
  local path = nigiri.fs.joinpath(tmpdir, "overwrite.txt")
  nigiri.fs.write(path, "first")
  nigiri.fs.write(path, "second")
  local content = nigiri.fs.read(path)
  eq(content, "second", "overwrite should replace content entirely")
  rmtree(tmpdir)
end)

case("write_empty_content", function()
  local tmpdir = mktmpdir()
  local path = nigiri.fs.joinpath(tmpdir, "empty.txt")
  nigiri.fs.write(path, "")
  eq(nigiri.fs.read(path), "", "empty file should round-trip as empty string")
  rmtree(tmpdir)
end)

case("write_large_content", function()
  local tmpdir = mktmpdir()
  local path = nigiri.fs.joinpath(tmpdir, "large.txt")
  local lines = {}
  for i = 1, 5000 do
    lines[i] = "line " .. i
  end
  local content = table.concat(lines, "\n") .. "\n"
  nigiri.fs.write(path, content)
  eq(nigiri.fs.read(path), content, "large file content mismatch")
  rmtree(tmpdir)
end)

case("write_preserves_content_exactly", function()
  local tmpdir = mktmpdir()
  local vectors = {
    { "with_nl", "line\n" },
    { "without_nl", "line" },
    { "special", "tab\there\nnewline\n\\backslash\n" },
  }
  for _, v in ipairs(vectors) do
    local path = nigiri.fs.joinpath(tmpdir, v[1] .. ".txt")
    nigiri.fs.write(path, v[2])
    eq(nigiri.fs.read(path), v[2], v[1] .. " content mismatch")
  end
  rmtree(tmpdir)
end)

if #failures > 0 then
  error(#failures .. " case(s) failed:\n\n" .. table.concat(failures, "\n\n"))
end
