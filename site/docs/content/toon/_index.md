+++
title = "TOON"
weight = 28
[extra]
group = "Guides"
+++

# TOON

[TOON](https://github.com/toon-format/spec/blob/main/SPEC.md) (Token-Oriented
Object Notation) is a compact text format for structured data sent to language
models. It drops repeated keys, quotes and braces from JSON, so a list of
records costs fewer tokens and stays readable.

Convert JSON to TOON with `nigiri.json.to_toon` in Lua or `nigiri.api.to_toon`
in Python.

## Example

JSON:

```json
{"users":[{"id":1,"name":"Alice"},{"id":2,"name":"Bob"}]}
```

TOON:

```text
users[2]{id,name}:
  1,Alice
  2,Bob
```

Objects become `key: value` lines with indentation for nested objects. Arrays
of objects that share the same fields become one table with a header naming
the slots. Other arrays use a list block.

## Lua

`nigiri.json.to_toon` takes a JSON string and returns a pair. On success the
first value is the TOON string and the second is nil. On invalid JSON the first
value is nil and the second is an error message.

```lua
local toon, err = nigiri.json.to_toon('{"name":"Alice","age":30}')
if not toon then
  print(err)
  return
end
print(toon)
-- name: Alice
-- age: 30
```

## Python

`nigiri.api.to_toon` takes a `str` and returns the TOON string. Invalid JSON
raises `ValueError`. A non-string argument raises `TypeError`.

```python
from nigiri.api import to_toon

text = to_toon('{"name":"Alice","age":30}')
print(text)
# name: Alice
# age: 30
```

The input must be a JSON string, not a Lua table or Python object. Encode the
data first with `nigiri.json.encode` or `json.dumps` when you start from a
value.
