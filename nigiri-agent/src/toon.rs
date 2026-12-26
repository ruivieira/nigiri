use serde_json::Value;
use thiserror::Error;
use toon_format::ToonError as FormatError;

#[derive(Debug, Error)]
pub enum ToonError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("TOON encode error: {0}")]
    Encode(#[from] FormatError),
}

pub fn json_to_toon(json: &[u8]) -> Result<String, ToonError> {
    let value: Value = serde_json::from_slice(json)?;
    Ok(toon_format::encode_default(&value)?)
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test_case(r#"{"name":"Alice","age":30}"#, "name: Alice\nage: 30" ; "simple_object")]
    #[test_case(
        r#"{"users":[{"id":1,"name":"Alice"},{"id":2,"name":"Bob"}]}"#,
        "users[2]{id,name}:\n  1,Alice\n  2,Bob" ; "array_of_uniform_objects"
    )]
    #[test_case(r#"{"user":{"name":"Alice"}}"#, "user:\n  name: Alice" ; "nested_object")]
    #[test_case(r#"[1,2,3]"#, "[3]: 1,2,3" ; "primitive_array")]
    #[test_case(r#""hello""#, "hello" ; "string_primitive")]
    #[test_case("42", "42" ; "number_primitive")]
    #[test_case("true", "true" ; "bool_primitive")]
    #[test_case("null", "null" ; "null_primitive")]
    fn encodes_json_to_toon(json: &str, expected: &str) {
        assert_eq!(json_to_toon(json.as_bytes()).unwrap(), expected);
    }

    #[test]
    fn invalid_json_reports_parse_error() {
        let error = json_to_toon(b"{invalid}").unwrap_err();
        assert!(matches!(error, ToonError::Json(_)));
        assert!(error.to_string().contains("invalid JSON"), "got: {error}");
    }
}
