//! Event names. nigiri emits events as OTLP logs, all at INFO, carrying their
//! payload in attributes rather than a body.

pub const EVENT_USER_PROMPT: &str = "nigiri.user_prompt";
pub const EVENT_API_REQUEST: &str = "nigiri.api_request";
pub const EVENT_API_ERROR: &str = "nigiri.api_error";
pub const EVENT_TOOL_RESULT: &str = "nigiri.tool_result";
pub const EVENT_TOOL_DECISION: &str = "nigiri.tool_decision";
