use std::ffi::c_void;

use mlua::{Lua, LuaSerdeExt, LuaString, Result as LuaResult, Table, Value};
use nigiri_lua_macro::{lua_fn, lua_table};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_saphyr::NonFiniteFloatPolicy;

use super::util::convert::{TableExt, reject_unknown_fields};
use super::util::pair::{Pair, err_pair, pair, try_pair};

const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;
const MAX_DEPTH: usize = 128;
/// Tables that claim to be arrays through the array metatable still fall back
/// to a map when the keys leave too many holes to fill with null.
const MAX_ARRAY_HOLES: usize = 4096;
/// Untagged tables whose integer keys are sparse stay maps, matching
/// `nigiri.json.encode`'s array detection.
const SPARSE_ARRAY_SAFE_LEN: usize = 10;
const SPARSE_ARRAY_RATIO: usize = 2;

struct EncodeOptions {
    sort_keys: bool,
    empty_tables_as_array: bool,
    indent_step: usize,
}

/// A YAML mapping key. Keys only need to serialize as scalars, and sorting
/// needs a stable textual form across mixed key types.
#[derive(Clone)]
enum YamlKey {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl YamlKey {
    fn sort_text(&self) -> String {
        match self {
            YamlKey::Bool(v) => v.to_string(),
            YamlKey::Int(v) => v.to_string(),
            YamlKey::Float(v) => v.to_string(),
            YamlKey::Str(v) => v.clone(),
        }
    }
}

impl Serialize for YamlKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            YamlKey::Bool(v) => serializer.serialize_bool(*v),
            YamlKey::Int(v) => serializer.serialize_i64(*v),
            YamlKey::Float(v) => serializer.serialize_f64(*v),
            YamlKey::Str(v) => serializer.serialize_str(v),
        }
    }
}

/// A Lua value converted to YAML-ready scalars, sequences and mappings.
/// Keeping Lua numbers as integers when they are integral is the reason this
/// does not serialize `mlua::Value` directly: mlua deserializes every Lua
/// number through `visit_f64`, and serde-saphyr writes integral floats with a
/// `.0` suffix (`80` becomes `80.0`).
#[derive(Clone)]
enum YamlNode {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<YamlNode>),
    Map(Vec<(YamlKey, YamlNode)>),
}

impl Serialize for YamlNode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            YamlNode::Null => serializer.serialize_unit(),
            YamlNode::Bool(v) => serializer.serialize_bool(*v),
            YamlNode::Int(v) => serializer.serialize_i64(*v),
            YamlNode::Float(v) => serializer.serialize_f64(*v),
            YamlNode::Str(v) => serializer.serialize_str(v),
            YamlNode::Seq(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            YamlNode::Map(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

fn number_node(value: f64) -> YamlNode {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= MAX_EXACT_INTEGER {
        YamlNode::Int(value as i64)
    } else {
        YamlNode::Float(value)
    }
}

fn scalar_key(value: Value) -> Result<YamlKey, String> {
    match value {
        Value::String(s) => s
            .to_str()
            .map(|s| YamlKey::Str(s.to_owned()))
            .map_err(|e| e.to_string()),
        Value::Integer(i) => Ok(YamlKey::Int(i)),
        Value::Number(f) => match number_node(f) {
            YamlNode::Int(i) => Ok(YamlKey::Int(i)),
            _ => Ok(YamlKey::Float(f)),
        },
        Value::Boolean(b) => Ok(YamlKey::Bool(b)),
        other => Err(format!(
            "yaml.encode: mapping keys must be strings, numbers or booleans, got {}",
            other.type_name()
        )),
    }
}

type ConvResult<T> = Result<T, String>;

fn table_node(
    lua: &Lua,
    table: &Table,
    options: &EncodeOptions,
    ancestors: &mut Vec<*const c_void>,
) -> ConvResult<YamlNode> {
    let pointer = table.to_pointer();
    if ancestors.contains(&pointer) {
        return Err("yaml.encode: cannot encode a table that contains itself".to_owned());
    }
    if ancestors.len() >= MAX_DEPTH {
        return Err(format!(
            "yaml.encode: cannot encode tables nested deeper than {MAX_DEPTH}"
        ));
    }
    ancestors.push(pointer);
    let result = table_node_inner(lua, table, options, ancestors);
    ancestors.pop();
    result
}

fn table_node_inner(
    lua: &Lua,
    table: &Table,
    options: &EncodeOptions,
    ancestors: &mut Vec<*const c_void>,
) -> ConvResult<YamlNode> {
    let mut entries = Vec::new();
    let mut has_non_int = false;
    let mut int_count = 0usize;
    let mut max_int = 0usize;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| e.to_string())?;
        match &key {
            Value::Integer(i) if *i > 0 => {
                int_count += 1;
                max_int = max_int.max(*i as usize);
            }
            _ => has_non_int = true,
        }
        entries.push((key, value));
    }

    let tagged = table.metatable().as_ref() == Some(&lua.array_metatable());
    let is_array = !has_non_int
        && if tagged {
            max_int - int_count <= MAX_ARRAY_HOLES
        } else if int_count == 0 {
            options.empty_tables_as_array
        } else {
            max_int <= SPARSE_ARRAY_SAFE_LEN || max_int <= SPARSE_ARRAY_RATIO * int_count
        };
    if is_array {
        let mut items = vec![YamlNode::Null; max_int.max(int_count)];
        for (key, value) in entries {
            let Value::Integer(i) = key else {
                continue;
            };
            let node = to_node(lua, &value, options, ancestors)?;
            items[i as usize - 1] = node;
        }
        return Ok(YamlNode::Seq(items));
    }

    let mut pairs = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let key = scalar_key(key)?;
        let node = to_node(lua, &value, options, ancestors)?;
        pairs.push((key, node));
    }
    if options.sort_keys {
        pairs.sort_by_key(|pair| pair.0.sort_text());
    }
    Ok(YamlNode::Map(pairs))
}

fn to_node(
    lua: &Lua,
    value: &Value,
    options: &EncodeOptions,
    ancestors: &mut Vec<*const c_void>,
) -> ConvResult<YamlNode> {
    match value {
        Value::Nil => Ok(YamlNode::Null),
        other if other.is_null() => Ok(YamlNode::Null),
        Value::Boolean(b) => Ok(YamlNode::Bool(*b)),
        Value::Integer(i) => Ok(YamlNode::Int(*i)),
        Value::Number(f) => Ok(number_node(*f)),
        Value::String(s) => s
            .to_str()
            .map(|s| YamlNode::Str(s.to_owned()))
            .map_err(|e| e.to_string()),
        Value::Table(table) => table_node(lua, table, options, ancestors),
        other => Err(format!(
            "yaml.encode: cannot encode a value of type {}",
            other.type_name()
        )),
    }
}

fn read_options(opts: Option<&Table>) -> LuaResult<EncodeOptions> {
    let mut options = EncodeOptions {
        sort_keys: false,
        empty_tables_as_array: false,
        indent_step: 2,
    };
    let Some(opts) = opts else {
        return Ok(options);
    };
    reject_unknown_fields(
        opts,
        &["sort_keys", "empty_tables_as_array", "indent"],
        "yaml.encode",
    )?;
    options.sort_keys = opts.opt_bool("sort_keys").unwrap_or(false);
    options.empty_tables_as_array = opts.opt_bool("empty_tables_as_array").unwrap_or(false);
    if let Some(indent) = opts.opt::<i64>("indent")? {
        if !(1..=64).contains(&indent) {
            return Err(mlua::Error::runtime(format!(
                "yaml.encode: indent must be an integer 1..64, got {indent}"
            )));
        }
        options.indent_step = indent as usize;
    }
    Ok(options)
}

/// Turn a Lua value into a YAML string. Most Lua types work, but
/// circular references will return an error. Integral numbers stay
/// integers (`80`, not `80.0`). Strings that YAML would resolve as
/// another type (`True`, `yes`, `1e3`, dates) are quoted.
///
/// @param value any Lua value to encode.
/// @param opts table? Optional. `sort_keys` (boolean) sorts mapping keys recursively; `empty_tables_as_array` (boolean) encodes an empty table as `[]` instead of `{}`; `indent` (integer 1..64) sets the indentation width.
/// @return (string?, string?) YAML string, or nil plus an error.
/// @example
/// local s, err = nigiri.yaml.encode({ name = "nigiri", tags = { "ai", "agent" } })
/// print(s)
///
/// local sorted = nigiri.yaml.encode({ b = 1, a = 2 }, { sort_keys = true })
#[lua_fn]
fn encode(lua: &Lua, value: Value, opts: Option<Table>) -> LuaResult<Pair<String>> {
    let options = read_options(opts.as_ref())?;
    let node = match to_node(lua, &value, &options, &mut Vec::new()) {
        Ok(node) => node,
        Err(message) => return Ok(err_pair(message)),
    };
    let result = if options.indent_step == 2 {
        serde_saphyr::to_string(&node)
    } else {
        let ser_options = serde_saphyr::ser_options! { indent_step: options.indent_step };
        serde_saphyr::to_string_with_options(&node, ser_options)
    };
    Ok(pair(result))
}

/// Parse a YAML string into a Lua value. Mappings become tables and
/// sequences become 1-indexed arrays.
///
/// @param str string YAML string to decode.
/// @return (any?, string?) Decoded value, or nil plus an error.
/// @example
/// local t, err = nigiri.yaml.decode("name: nigiri\nversion: 1")
/// print(t.name) -- nigiri
#[lua_fn]
fn decode(lua: &Lua, str: LuaString) -> LuaResult<Pair<Value>> {
    // The YAML 1.2 core schema: `yes` stays a string and `.inf` is a float.
    let options = serde_saphyr::options! {
        strict_booleans: true,
        non_finite_float_policy: NonFiniteFloatPolicy::PassThrough,
    };
    let value: serde_value::Value = try_pair!(serde_saphyr::from_slice_with_options(
        &str.as_bytes(),
        options
    ));
    Ok((Some(lua.to_value(&value)?), None))
}

lua_table! {
    /// YAML encoding and decoding. Works the same way as `nigiri.json`,
    /// but for YAML formatted strings.
    ///
    /// ```lua
    /// local t = nigiri.yaml.decode("greeting: hello")
    /// print(t.greeting)
    /// ```
    "nigiri.yaml" => pub(crate) fn create_yaml_table(), DOCS [
        encode, decode,
    ]
}

#[cfg(test)]
mod tests {
    use mlua::Lua;
    use test_case::test_case;

    fn lua_with_yaml() -> Lua {
        let lua = Lua::new();
        let yaml = super::create_yaml_table(&lua).unwrap();
        lua.globals().set("yaml", yaml).unwrap();
        lua
    }

    #[test]
    fn decode_string() {
        let lua = lua_with_yaml();
        let result: i64 = lua
            .load(r#"local t, err = yaml.decode('x: 42'); return t.x"#)
            .eval()
            .unwrap();
        assert_eq!(result, 42);
    }

    #[test_case("yes", "string" ; "yaml_1_1_boolean_stays_string")]
    #[test_case("true", "boolean" ; "yaml_1_2_boolean")]
    #[test_case(".inf", "number" ; "infinity_is_a_float")]
    fn decode_scalar_type(scalar: &str, expected: &str) {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(format!("return type(yaml.decode('x: {scalar}').x)"))
            .eval()
            .unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn decode_keeps_integer_keys() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load("return yaml.decode('200: ok')[200]")
            .eval()
            .unwrap();
        assert_eq!(result, "ok");
    }

    #[test_case(r#"":\n  - :\n  bad""# ; "invalid_yaml")]
    #[test_case(r#""\xff""# ; "non_utf8")]
    fn decode_error_returns_nil_and_message(input: &str) {
        let lua = lua_with_yaml();
        let (is_nil, has_err): (bool, bool) = lua
            .load(format!(
                "local t, err = yaml.decode({input}); return t == nil, err ~= nil"
            ))
            .eval()
            .unwrap();
        assert!(is_nil);
        assert!(has_err);
    }

    #[test]
    fn roundtrip() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local t = {name = "test", count = 3}
                local s = yaml.encode(t)
                local t2 = yaml.decode(s)
                return t2.name .. ":" .. tostring(t2.count)
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(result, "test:3");
    }

    #[test]
    fn encode_integral_numbers_stay_integers() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local s = yaml.encode({ containerPort = 80, ratio = 1.5 })
                return s
                "#,
            )
            .eval()
            .unwrap();
        assert!(result.contains("containerPort: 80\n"), "{result}");
        assert!(!result.contains("80.0"), "{result}");
        assert!(result.contains("ratio: 1.5\n"), "{result}");
    }

    #[test]
    fn encode_integer_map_keys_stay_integers() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local s = yaml.encode({ [200] = "ok" })
                return s
                "#,
            )
            .eval()
            .unwrap();
        assert!(result.contains("200: ok"), "{result}");
        assert!(!result.contains("200.0"), "{result}");
    }

    #[test]
    fn encode_sort_keys_is_recursive_and_stable() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local s = yaml.encode({ z = 1, a = { m = 2, b = 3 } }, { sort_keys = true })
                return s
                "#,
            )
            .eval()
            .unwrap();
        let a = result
            .find("a:")
            .unwrap_or_else(|| panic!("a section: {result:?}"));
        let b = result
            .find("b: 3")
            .unwrap_or_else(|| panic!("b inside a: {result:?}"));
        let m = result
            .find("m: 2")
            .unwrap_or_else(|| panic!("m inside a: {result:?}"));
        let z = result
            .find("z: 1")
            .unwrap_or_else(|| panic!("z: {result:?}"));
        assert!(a < b && b < m && m < z, "{result}");
    }

    #[test]
    fn encode_quotes_ambiguous_strings() {
        let lua = lua_with_yaml();
        let (encoded, decoded): (String, String) = lua
            .load(
                r#"
                local values = {
                  truthy = "True",
                  yesno = "yes",
                  nullish = "NULL",
                  tilde = "~",
                  sci = "1e3",
                  hex = "0x10",
                  under = "1_000",
                  date = "2026-12-30",
                  dash = "- x",
                  question = "? x",
                  hash = "a #b",
                }
                local s = yaml.encode(values)
                local t = yaml.decode(s)
                local parts = {}
                for key, value in pairs(values) do
                  parts[#parts + 1] = key .. "=" .. type(t[key]) .. ":" .. tostring(t[key])
                end
                table.sort(parts)
                return s, table.concat(parts, "|")
                "#,
            )
            .eval()
            .unwrap();
        let entries = [
            ("truthy", "True"),
            ("yesno", "yes"),
            ("nullish", "NULL"),
            ("tilde", "~"),
            ("sci", "1e3"),
            ("hex", "0x10"),
            ("under", "1_000"),
            ("date", "2026-12-30"),
            ("dash", "- x"),
            ("question", "? x"),
            ("hash", "a #b"),
        ];
        for (key, value) in entries {
            let prefix = format!("{key}:");
            let line = encoded
                .lines()
                .find(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| panic!("missing {key} in {encoded:?}"));
            let raw = line[prefix.len()..].trim();
            assert!(
                (raw.starts_with('"') && raw.ends_with('"'))
                    || (raw.starts_with('\'') && raw.ends_with('\'')),
                "{key} must be quoted, got {raw:?} in {encoded:?}"
            );
            assert_eq!(&raw[1..raw.len() - 1], value, "quoted {key} in {encoded:?}");
        }
        let expected: String = {
            let mut sorted = entries.to_vec();
            sorted.sort_by_key(|(key, _)| *key);
            sorted
                .iter()
                .map(|(key, value)| format!("{key}=string:{value}"))
                .collect::<Vec<_>>()
                .join("|")
        };
        assert_eq!(decoded, expected);
    }

    #[test]
    fn encode_multiline_string_roundtrips() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local patch = "kind: ClusterConfiguration\napiServer:\n  extraArgs:\n    v: 1\n"
                local s = yaml.encode({ kubeadmConfigPatches = { patch } })
                local t = yaml.decode(s)
                return t.kubeadmConfigPatches[1]
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(
            result,
            "kind: ClusterConfiguration\napiServer:\n  extraArgs:\n    v: 1\n"
        );
    }

    #[test]
    fn decode_roundtrip_keeps_empty_sequence() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local t = yaml.decode("a: []")
                return yaml.encode(t)
                "#,
            )
            .eval()
            .unwrap();
        assert!(result.contains("a: []"), "{result}");
    }

    #[test]
    fn encode_empty_table_option() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                local plain = yaml.encode({ items = {} })
                local listed = yaml.encode({ items = {} }, { empty_tables_as_array = true })
                return plain .. "---" .. listed
                "#,
            )
            .eval()
            .unwrap();
        assert!(result.starts_with("items: {}\n---"), "{result}");
        assert!(result.ends_with("items: []\n"), "{result}");
    }

    #[test]
    fn encode_indent_option() {
        let lua = lua_with_yaml();
        let result: String = lua
            .load(
                r#"
                return yaml.encode({ a = { b = 1 } }, { indent = 4 })
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(result, "a:\n    b: 1\n");
    }

    #[test]
    fn encode_rejects_unknown_option() {
        let lua = lua_with_yaml();
        let (ok, message): (bool, String) = lua
            .load(
                r#"
                local ok, err = pcall(yaml.encode, {}, { bogus = true })
                return ok, tostring(err)
                "#,
            )
            .eval()
            .unwrap();
        assert!(!ok);
        assert!(message.contains("bogus"), "{message}");
    }

    #[test]
    fn encode_error_returns_nil_and_message() {
        let lua = lua_with_yaml();
        let (is_nil, has_err): (bool, bool) = lua
            .load(
                r#"
                local bad = {}
                bad.self_ref = bad
                local s, err = yaml.encode(bad)
                return s == nil, err ~= nil
                "#,
            )
            .eval()
            .unwrap();
        assert!(is_nil);
        assert!(has_err);
    }
}
