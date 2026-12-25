//! One test that walks the whole path: `init`, an emit, `shutdown`, and a real
//! socket on the other end. It owns the process-wide state in `nigiri_otel`, so
//! it lives in its own test binary.

use std::collections::BTreeMap;
use std::time::Duration;

use nigiri_config::TelemetryConfig;
use nigiri_otel::metrics::SESSION_COUNT;
use serde_json::Value;

mod support;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const METRICS_PATH: &str = "/v1/metrics";
const EXPORTER_OTLP: &str = "otlp";
const PROTOCOL_HTTP_JSON: &str = "http/json";
const SERVICE_NAME: &str = "nigiri-test";
const HEADER_NAME: &str = "x-team";
const HEADER_VALUE: &str = "core";

#[test]
fn a_session_count_reaches_the_collector() {
    support::isolate_env();
    let (endpoint, server) = support::serve_once();
    let config = TelemetryConfig {
        enabled: Some(true),
        metrics_exporter: Some(EXPORTER_OTLP.to_string()),
        protocol: Some(PROTOCOL_HTTP_JSON.to_string()),
        endpoint: Some(endpoint),
        service_name: Some(SERVICE_NAME.to_string()),
        headers: Some(BTreeMap::from([(
            HEADER_NAME.to_string(),
            HEADER_VALUE.to_string(),
        )])),
        ..TelemetryConfig::default()
    };

    nigiri_otel::init(&config).expect("telemetry should start");
    assert!(nigiri_otel::enabled());

    nigiri_otel::emit::session_started(nigiri_otel::emit::START_FRESH, None);
    nigiri_otel::shutdown(SHUTDOWN_TIMEOUT);
    assert!(
        !nigiri_otel::enabled(),
        "shutdown should flip the fast path"
    );

    let request = server.join().expect("server thread");
    assert_eq!(request.target, METRICS_PATH);
    assert!(
        request
            .headers
            .contains(&(HEADER_NAME.to_string(), HEADER_VALUE.to_string()))
    );

    let body: Value = serde_json::from_slice(&request.body).expect("valid OTLP/JSON");
    let scope = &body["resourceMetrics"][0]["scopeMetrics"][0];
    assert_eq!(scope["metrics"][0]["name"], SESSION_COUNT.name);
    assert_eq!(scope["metrics"][0]["sum"]["dataPoints"][0]["asInt"], "1");

    let service = body["resourceMetrics"][0]["resource"]["attributes"]
        .as_array()
        .expect("resource attributes")
        .iter()
        .find(|kv| kv["key"] == "service.name")
        .expect("service.name is always exported");
    assert_eq!(service["value"]["stringValue"], SERVICE_NAME);
}
