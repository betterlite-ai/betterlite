use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_error::normalize::Normalizer;
use betterlite_logging::callback_logger::resolver::LoggerResolver as _;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::span_error::ErrorInformationConfig;
use betterlite_models::decisions::Json;
use betterlite_server_management::management_effects::fixtures::harness::{exception, parent_span};
use chrono::Utc;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};

use super::{loaded, state_from, variables};
use crate::app::callbacks::telemetry::auth::AuthPhases;
use crate::app::callbacks::telemetry::{ManagementTelemetry, build_lifecycle};
use crate::management_payload::otel_span::{
    ManagementSpanCall, ManagementSpanDeps, emit_management_span,
};
use crate::state::ServerState;
use crate::virtual_key_auth::ports::SpendScopes;

const OTEL_CALLBACK: &str = "litellm_settings:\n  callbacks: [\"otel\"]\n";
const LEGACY: [(&str, &str); 1] = [("OTEL_EXPORTER", "in_memory")];
const V2: [(&str, &str); 2] = [("LITELLM_OTEL_V2", "true"), ("OTEL_EXPORTER", "in_memory")];
const SECRET: &str = "sk-management-secret";
const CHAT_ROUTE: &str = "/v1/chat/completions";

fn policy() -> Arc<ProxyPolicy> {
    Arc::new(ProxyPolicy {
        no_proxy: String::new(),
        primary: BTreeMap::new(),
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    })
}

// B3858's legacy lifecycle writing into an exporter the test reads, as OTEL_EXPORTER=in_memory selects
fn recording_transport(exporter: &InMemorySpanExporter) -> ManagementTelemetry {
    let config = loaded(OTEL_CALLBACK);
    let environment = variables(&LEGACY);
    let lifecycle = build_lifecycle(&config, &environment, &policy(), exporter.clone()).unwrap();
    ManagementTelemetry {
        lifecycle: Arc::new(lifecycle),
        error_info: ErrorInformationConfig {
            normalizer: Normalizer::new().unwrap(),
            redactor: None,
            log_client_error_tracebacks: false,
        },
    }
}

// B1228 sanitizes a key generation answer and hands it to the transport under the request's server span
async fn sent(otel_v2_enabled: bool, failed: bool) -> (LiveSpan, Vec<SpanData>) {
    let exporter = InMemorySpanExporter::default();
    let transport = recording_transport(&exporter);
    let server = parent_span();
    let answer = format!(r#"{{"key":"{SECRET}","token":"{SECRET}","key_alias":"ops-key"}}"#);
    let result: Json = serde_json::from_str(&answer).unwrap();
    let raised = exception();
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let now = Utc::now();
    let deps = ManagementSpanDeps {
        transport: Some(&transport),
        otel_v2_enabled,
        body_settings: &body_settings,
        limits: &limits,
    };
    let call = ManagementSpanCall {
        function_name: "generate_key_fn",
        http_request: None,
        parent_otel_span: Some(&server),
        start_time: now,
        end_time: now,
        result: Some(&result),
        exception: failed.then_some(&raised),
    };
    emit_management_span(deps, call).await.unwrap();
    (server, exporter.get_finished_spans().unwrap())
}

fn keys(span: &SpanData) -> Vec<&str> {
    span.attributes
        .iter()
        .map(|attribute| attribute.key.as_str())
        .collect()
}

#[tokio::test]
async fn the_management_success_span_carries_the_sanitized_answer_under_the_server_span() {
    let (server, spans) = sent(false, false).await;
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.name.as_ref(), "generate_key_fn");
    assert_eq!(span.span_context.trace_id(), server.context.trace_id());
    assert_eq!(span.parent_span_id, server.context.span_id());
    let keys = keys(span);
    assert!(keys.contains(&"response.key_alias"), "{keys:?}");
    assert!(!keys.contains(&"response.key"), "{keys:?}");
    assert!(!keys.contains(&"response.token"), "{keys:?}");
    assert!(
        span.attributes
            .iter()
            .all(|attribute| !attribute.value.as_str().contains(SECRET))
    );
}

#[tokio::test]
async fn the_management_failure_span_carries_the_exception_and_no_answer() {
    let (server, spans) = sent(false, true).await;
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].parent_span_id, server.context.span_id());
    let keys = keys(&spans[0]);
    assert!(keys.contains(&"exception"), "{keys:?}");
    assert!(
        keys.iter().all(|key| !key.starts_with("response.")),
        "{keys:?}"
    );
}

#[tokio::test]
async fn the_v2_span_mode_sends_no_management_span() {
    let (_server, spans) = sent(true, false).await;
    assert!(spans.is_empty());
}

#[tokio::test]
async fn the_callback_slot_keeps_a_management_transport_only_without_v2() {
    let legacy = state_from(OTEL_CALLBACK, &LEGACY);
    assert!(legacy.callback_loggers.management.is_some());
    let v2 = state_from(OTEL_CALLBACK, &V2);
    assert!(v2.callback_loggers.management.is_none());
}

// the adapter over the slot's runtime after the catalog resolved otel, as fill_registry does; the caller keeps the state alive
fn phases(state: &ServerState) -> AuthPhases {
    let otel = state.callback_loggers.resolve("otel", &BTreeMap::new());
    assert!(otel.unwrap().is_some());
    let runtime = state.callback_loggers.runtime.as_ref().unwrap();
    AuthPhases {
        spend: SpendScopes {
            scope: Arc::clone(&state.virtual_key_auth.counters),
        },
        runtime: Some(Arc::clone(runtime)),
    }
}

#[tokio::test]
async fn the_auth_phase_is_a_live_span_named_for_the_route_under_the_v2_logger() {
    let state = state_from(OTEL_CALLBACK, &V2);
    let phase = phases(&state).phase(CHAT_ROUTE).unwrap();
    let data = phase.span.lock().exported_data().unwrap();
    assert_eq!(data.name.as_ref(), "auth /v1/chat/completions");
}

#[tokio::test]
async fn without_v2_the_auth_phase_opens_no_span() {
    let state = state_from(OTEL_CALLBACK, &LEGACY);
    assert!(phases(&state).phase(CHAT_ROUTE).is_none());
}
