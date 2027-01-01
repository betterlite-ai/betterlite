use super::super::rejection::{Failures, Mode};
use super::super::{auth, management_transport};
use super::super::{auth::RequestState, published::Published};
use super::super::{request::mount, start};
use super::{REMOTE, TRACE};
use crate::app::callbacks::auth_failure;
use crate::app::callbacks::tenant_destinations::tests::support::build_auth;
use crate::app::inference::chat_stream::tests::logging_state;
use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;
use crate::virtual_key_auth::authorize;
use async_trait::async_trait;
use axum::http::StatusCode;
use axum::{body::Body, http::Request, response::IntoResponse as _};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_logging::otel::legacy_lifecycle::lifecycle::{LifecycleCall, LifecycleEvent};
use betterlite_logging::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use betterlite_logging::otel::legacy_policy::capture::LoggingFlags;
use betterlite_logging::otel::plumbing::context::context_slots::AnchoredSpan;
use betterlite_logging::otel::proxy_runtime::slot::{
    anchor_request_root, enter_request_slot, request_slot_scope,
};
use betterlite_logging::otel::service::post_call::FAILED_REQUEST_SPAN_NAME;
use betterlite_logging::otel::v2_callback::registry::V2Registry;
use betterlite_models::model_registration::JsonObject;
use futures_util::FutureExt as _;
use opentelemetry::context::FutureExt as _;
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry::{Context, KeyValue, trace::Tracer as _};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::future::pending;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tokio::sync::oneshot;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::logger_runtime::legacy::start_proxy_request_span;
use betterlite_server_management::management_payload::otel_span::{
    ManagementSpanCall, ManagementSpanDeps, emit_management_span,
};
use chrono::Utc;
use opentelemetry::trace::{Span as _, Status, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use rstest::rstest;

use crate::routes::tests::state_in;

#[derive(Clone, Copy, Debug)]
enum ManagementMode {
    Explicit,
    Ambient,
    V2,
}

#[rstest]
#[case::success(false, ManagementMode::Explicit)]
#[case::failure(true, ManagementMode::Explicit)]
#[case::request_success(false, ManagementMode::Ambient)]
#[case::request_failure(true, ManagementMode::Ambient)]
#[case::v2(false, ManagementMode::V2)]
#[tokio::test]
async fn management_legacy_only(#[case] failed: bool, #[case] mode: ManagementMode) {
    let v2 = matches!(mode, ManagementMode::V2);
    let explicit = !matches!(mode, ManagementMode::Ambient);
    let (state, sink, _provider) = recording_legacy("callbacks");
    let transport = state.callback_loggers.management.as_deref().unwrap();
    let lifecycle = &transport.lifecycle;
    let now = Utc::now();
    let parent = start_proxy_request_span(&lifecycle.tracer, SpanTime::DateTime(now), 0, None);
    let deps = ManagementSpanDeps {
        transport: Some(transport),
        otel_v2_enabled: v2,
        body_settings: &Settings::default(),
        limits: &ApiLimits::default(),
    };
    let result = serde_json::from_str(r#"{"api_key":"sensitive","name":"kept"}"#).unwrap();
    let exception =
        failed.then(|| failure_facts("BadRequest", "bad request".to_owned(), Some(400)));
    let call = ManagementSpanCall {
        function_name: "create_key",
        http_request: None,
        parent_otel_span: explicit.then_some(&parent),
        start_time: now,
        end_time: now,
        result: Some(&result),
        exception: exception.as_ref(),
    };
    let request = Arc::new(RequestState::default());
    if !explicit {
        request.legacy.set(parent.clone()).unwrap();
    }
    emit_management_span(deps, call)
        .with_context(Context::current().with_value(Arc::downgrade(&request)))
        .await
        .unwrap();
    let spans = sink.get_finished_spans().unwrap();
    if v2 {
        assert!(spans.is_empty());
        assert!(parent.lock().is_recording());
        return;
    }
    let [endpoint, server] = spans.as_slice() else {
        panic!("expected a management child and its parent")
    };
    assert_eq!(endpoint.name, "create_key");
    assert_eq!(endpoint.parent_span_id, server.span_context.span_id());
    assert_eq!(matches!(endpoint.status, Status::Error { .. }), failed);
    assert!(
        !endpoint
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "response.api_key")
    );
    let kept = endpoint
        .attributes
        .iter()
        .any(|entry| entry.key.as_str() == "response.name" && entry.value.to_string() == "kept");
    assert_eq!(kept, !failed);
}

#[test]
fn shared_span_forwards_sdk_operations() {
    let sink = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(sink.clone())
        .build();
    let registry = Arc::new(V2Registry::default());
    let published = Published {
        provider,
        registry: Arc::downgrade(&registry),
    };
    let tracer = published.tracer("test");
    let mut span = tracer.start("before");
    assert!(span.is_recording());
    let original = span.span_context().clone();
    span.update_name("renamed");
    span.set_status(Status::Ok);
    span.set_attribute(KeyValue::new("attribute", "recorded"));
    span.add_event("event", Vec::new());
    span.add_link(original.clone(), Vec::new());
    span.end();
    assert!(!span.is_recording());
    let spans = sink.get_finished_spans().unwrap();
    let [finished] = spans.as_slice() else {
        panic!("expected a single end")
    };
    assert_eq!(finished.span_context, original);
    assert_eq!(finished.name, "renamed");
    assert_eq!(finished.status, Status::Ok);
    assert!(
        finished
            .attributes
            .contains(&KeyValue::new("attribute", "recorded"))
    );
    assert_eq!(finished.events.iter().next().unwrap().name, "event");
    assert_eq!(finished.links.iter().next().unwrap().span_context, original);
}

#[tokio::test]
async fn legacy_auth_shares_tracer() {
    let environment = BTreeMap::from([("OTEL_EXPORTER".to_owned(), "in_memory".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("litellm_settings:\n  callbacks: [otel]")
    .unwrap();
    let state = state_in(&config, environment);
    let adapter = state.virtual_key_auth.telemetry.as_ref().unwrap();
    let management = state.callback_loggers.management.as_ref().unwrap();
    assert!(adapter.has_route_setter());
    let request = Arc::new(RequestState::default());
    let _guard = Context::current()
        .with_value(Arc::downgrade(&request))
        .attach();
    let headers = BTreeMap::from([
        ("traceparent".to_owned(), REMOTE.to_owned()),
        ("tracestate".to_owned(), "vendor=opaque".to_owned()),
        ("authorization".to_owned(), "Bearer secret".to_owned()),
    ]);
    let span = adapter.start_request_span(Utc::now(), &headers);
    adapter.set_route_attributes(&span, "/key/123", Some("/key/{key}"));
    let live = request.legacy.get().unwrap();
    let registered = management
        .lifecycle
        .live
        .get(live.context.span_id())
        .unwrap();
    assert!(Arc::ptr_eq(&registered.span, &live.span));
    assert!(live.has_attribute("http.route"));
    assert!(live.has_attribute("url.path"));
    assert_eq!(live.context.trace_id().to_string(), TRACE);
    let parent = serde_json::to_string(&span).unwrap();
    assert!(parent.contains(&live.context.span_id().to_string()));
    assert!(parent.contains("vendor=opaque"));
    assert!(!parent.contains("secret"));
    live.lock().end();
}

#[rstest]
#[case::cancelled(true)]
#[case::completed(false)]
#[tokio::test]
async fn legacy_status_and_resolver(#[case] cancelled: bool) {
    let environment = BTreeMap::from([("OTEL_EXPORTER".to_owned(), "in_memory".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("litellm_settings:\n  callbacks: [otel]")
    .unwrap();
    let state = state_in(&config, environment);
    let slot = &state.callback_loggers;
    let logger = slot
        .resolver()
        .resolve("otel", &BTreeMap::new())
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&logger, &slot.existing("otel").unwrap()));
    let adapter = state.virtual_key_auth.telemetry.as_ref().unwrap();
    let request = Request::get("/v1/models")
        .extension(Arc::clone(&state))
        .body(Body::empty())
        .unwrap();
    let retained = OnceCell::new();
    let serving = mount(request, |_request| async {
        let _span = adapter.start_request_span(Utc::now(), &BTreeMap::new());
        let scoped = RequestState::current().unwrap();
        retained.set(scoped.legacy.get().unwrap().clone()).unwrap();
        if cancelled {
            pending::<()>().await;
        }
        "streaming".into_response()
    });
    let response = serving.now_or_never();
    assert_eq!(response.is_none(), cancelled);
    assert_eq!(retained.get().unwrap().lock().is_recording(), !cancelled);
    drop(response);
    assert!(!retained.get().unwrap().lock().is_recording());
}

#[tokio::test]
async fn v2_uses_the_server_route() {
    let env = BTreeMap::from([("LITELLM_OTEL_V2".to_owned(), "true".to_owned())]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("")
    .unwrap();
    let state = state_in(&config, env);
    assert!(state.callback_loggers.management.is_none());
    let adapter = state.virtual_key_auth.telemetry.as_ref().unwrap();
    assert!(!adapter.has_route_setter());
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(InMemorySpanExporter::default())
        .build();
    let tracer = provider.tracer("test");
    let span = tracer.start("request");
    let id = span.span_context().span_id();
    let server = Context::current_with_span(span);
    let parent = {
        let _attached = server.clone().attach();
        adapter.start_request_span(Utc::now(), &BTreeMap::new())
    };
    assert!(
        serde_json::to_string(&parent)
            .unwrap()
            .contains(&id.to_string())
    );
    request_slot_scope(async {
        let anchor = AnchoredSpan {
            context: server.span().span_context().clone(),
            http_route: Some("/v1/models".to_owned()),
        };
        anchor_request_root(anchor, server);
        let nested = Context::current_with_span(tracer.start("nested"));
        let _attached = nested.attach();
        let anchored = adapter.start_request_span(Utc::now(), &BTreeMap::new());
        assert_eq!(
            serde_json::to_string(&anchored).unwrap(),
            serde_json::to_string(&parent).unwrap()
        );
    })
    .await;
}

#[tokio::test]
async fn disabled_leaves_no_provider() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let state = state_in(&config, BTreeMap::new());
    start(&state);
    assert!(state.virtual_key_auth.telemetry.is_none());
    let runtime = state.callback_loggers.runtime.as_ref().unwrap();
    assert!(runtime.published.lock().unwrap().is_none());
}

struct Refusal;
#[async_trait]
impl AuthFailureHook for Refusal {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        assert_eq!(call.route, "/v1/chat/completions");
        Err(HookError::Raised)
    }
}

#[tokio::test]
async fn failure_preserves_rejection() {
    let adapter = Failures {
        previous: Arc::new(Refusal),
        mode: Mode::Wrapped,
        post_call: true,
    };
    let sink = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(sink.clone())
        .build();
    let context = Context::current_with_span(provider.tracer("test").start("request"));
    let call = FailureHookCall {
        request_data: &JsonObject::new(),
        original: &AuthFailure::Http {
            detail: "missing key".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: false,
        },
        identity: &build_auth("{}"),
        error_type: ProxyErrorTypes::AuthError,
        route: "/v1/chat/completions",
    };
    let result = adapter.transform(call).with_context(context.clone()).await;
    assert!(matches!(result, Err(HookError::Raised)));
    context.span().end();
    let spans = sink.get_finished_spans().unwrap();
    let [failed] = spans.as_slice() else {
        panic!("expected the original server span")
    };
    assert!(matches!(failed.status, Status::Error { .. }));
}

#[tokio::test]
async fn legacy_signals_share_lifecycle() {
    let environment = BTreeMap::from([
        ("OTEL_EXPORTER".to_owned(), "console".to_owned()),
        (
            "LITELLM_OTEL_INTEGRATION_ENABLE_METRICS".to_owned(),
            "true".to_owned(),
        ),
        (
            "LITELLM_OTEL_INTEGRATION_ENABLE_EVENTS".to_owned(),
            "true".to_owned(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("litellm_settings:\n  callbacks: [otel]")
    .unwrap();
    let state = state_in(&config, environment);
    let slot = &state.callback_loggers;
    let lifecycle = &slot.management.as_ref().unwrap().lifecycle;
    assert!(lifecycle.metrics.is_some());
    assert!(lifecycle.events.as_ref().unwrap().enable_events);
    let logger = slot
        .resolver()
        .resolve("otel", &BTreeMap::new())
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&logger, &slot.existing("otel").unwrap()));
}

#[tokio::test]
async fn legacy_filter_validation() {
    let config=ConfigLoader{lookup:BTreeMap::new()}.load("litellm_settings:\n  callbacks: [otel]\ncallback_settings:\n  otel:\n    attributes:\n      include_list: [bad_attribute]").unwrap();
    let state = state_in(&config, BTreeMap::new());
    let Err(error) = &state.callback_loggers.runtime else {
        panic!("invalid metric filter reached request serving")
    };
    assert!(error.to_string().contains("bad_attribute"));
}

#[tokio::test]
async fn delayed_stream_success() {
    use axum::body::to_bytes;
    use futures_util::stream;
    use std::convert::Infallible;
    let environment = BTreeMap::from([("OTEL_EXPORTER".to_owned(), "in_memory".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("litellm_settings:\n  callbacks: [otel]")
    .unwrap();
    let state = state_in(&config, environment);
    let adapter = state.virtual_key_auth.telemetry.as_ref().unwrap();
    let request = Request::post("/v1/chat/completions")
        .extension(Arc::clone(&state))
        .body(Body::empty())
        .unwrap();
    let lifecycle = Arc::clone(
        &state
            .callback_loggers
            .management
            .as_ref()
            .unwrap()
            .lifecycle,
    );
    let (release, queued) = oneshot::channel();
    let (send, job) = oneshot::channel();
    let response = mount(request, |_| async {
        let start = Utc::now();
        let carrier = adapter.start_request_span(start, &BTreeMap::new());
        let root = RequestState::current().unwrap().legacy.get().unwrap().clone();
        let logging = logging_state();
        let tracker = state.shared.http.tracker.clone();
        let body = Body::from_stream(stream::once(async move {
            let tracked = tracker.spawn(async move {
                queued.await.unwrap();
                enter_request_slot(logging.request_slot, async {
                    assert!(root.lock().is_recording());
                    let metadata = serde_json::json!({"litellm_params":{"metadata":{"litellm_parent_otel_span":carrier}},
                        "standard_logging_object":{"metadata":{"user_api_key_team_id":"ops"}}});
                    lifecycle.handle(&LifecycleCall{
                        kwargs:&serde_json::from_value(metadata).unwrap(),
                        response:None,start_time:SpanTime::DateTime(start),end_time:SpanTime::DateTime(Utc::now()),
                        flags:LoggingFlags::default(),exception:None,
                    },LifecycleEvent::Success).unwrap();
                    assert!(!root.lock().is_recording());
                }).await;
            });
            send.send(tracked).unwrap();
            Ok::<_,Infallible>("data: [DONE]\n\n")
        }));
        body.into_response()
    }).await;
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes, "data: [DONE]\n\n");
    release.send(()).unwrap();
    job.await.unwrap().await.unwrap();
}

fn recording_legacy(list: &str) -> (Arc<ServerState>, InMemorySpanExporter, SdkTracerProvider) {
    let environment = BTreeMap::from([("OTEL_EXPORTER".to_owned(), "in_memory".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!("litellm_settings:\n  {list}: [otel]"))
    .unwrap();
    let mut state = state_in(&config, environment);
    let sink = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(sink.clone())
        .build();
    let mut adapter = management_transport(
        &config,
        &state.shared.environment,
        &state.shared.client.policy,
        false,
        Arc::new(config.sections.logging_privacy),
    )
    .unwrap()
    .unwrap();
    let transport = Arc::get_mut(&mut adapter).unwrap();
    // Release the erased logger's lifecycle while substituting the recording tracer.
    transport.logger = state.callback_loggers.existing("otel").unwrap();
    Arc::get_mut(&mut transport.lifecycle).unwrap().tracer = provider.tracer("test");
    let privacy = Arc::new(config.sections.logging_privacy);
    transport.logger = Arc::new(LegacyOtelLogger::new(
        Arc::clone(&transport.lifecycle),
        privacy,
    ));
    let gateway = Arc::get_mut(&mut state).unwrap();
    gateway.auth_key_validation.has_database = true;
    gateway.callback_loggers.management = Some(adapter);
    auth::install(&mut gateway.virtual_key_auth, &gateway.callback_loggers);
    (state, sink, provider)
}

struct OverBudget(&'static str);

#[async_trait]
impl MasterKeyResolver for OverBudget {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(AuthFailure::BudgetExceeded {
            message: "private budget details".to_owned(),
            status_code: Some(422),
            llm_provider: self.0.to_owned(),
        })
    }
}

async fn legacy_denial(
    list: &str,
    data: &'static str,
    budget: Option<OverBudget>,
    status: StatusCode,
) -> Vec<SpanData> {
    let (state, sink, _provider) = recording_legacy(list);
    let mut builder = Request::post("/v1/chat/completions");
    if let Some(resolver) = budget {
        *state.master_database_auth.resolver.lock().unwrap() = Some(Arc::new(resolver));
        builder = builder.header("authorization", "Bearer sk-virtual");
    }
    auth_failure::install(&state);
    start(&state);
    let request = builder
        .header("content-type", "application/json")
        .extension(Arc::clone(&state))
        .body(Body::from(data))
        .unwrap();
    let response = mount(request, |incoming| async move {
        let master = Some(SecretString::from("sk-master".to_owned()));
        let denied = Box::pin(authorize(state, master, incoming, stage_failure_response))
            .await
            .unwrap_err();
        *denied.response
    })
    .await;
    assert_eq!(response.status(), status);
    // Rejected requests close at the failure hook or the global exception handler, before the body drops.
    sink.get_finished_spans().unwrap()
}

#[rstest]
#[case::ordinary(r#"{"model":"tracing-chat","messages":[]}"#, StatusCode::UNAUTHORIZED)]
#[case::deferred("{", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn legacy_missing_key(#[case] data: &'static str, #[case] status: StatusCode) {
    let spans = legacy_denial("callbacks", data, None, status).await;
    let [failed, server] = spans.as_slice() else {
        panic!("expected the failure child and its legacy parent")
    };
    assert_eq!(failed.name, FAILED_REQUEST_SPAN_NAME);
    assert_eq!(failed.parent_span_id, server.span_context.span_id());
    assert_legacy_rejection(server);
}

fn assert_legacy_rejection(server: &SpanData) {
    assert_eq!(server.status, Status::error(""));
    let classes: Vec<_> = server
        .attributes
        .iter()
        .filter(|attr| attr.key.as_str() == "error.type")
        .map(|attr| attr.value.to_string())
        .collect();
    assert_eq!(classes, ["Exception"]);
    // A plain exception has no code, so the legacy hook writes 500 before auth converts the HTTP response.
    assert!(
        !server
            .attributes
            .iter()
            .any(|attr| attr.key.as_str() == "error.code")
    );
    assert!(
        server
            .attributes
            .iter()
            .any(|attr| attr.key.as_str() == "http.response.status_code"
                && attr.value.to_string() == "500")
    );
    let [event] = server.events.events.as_slice() else {
        panic!("expected one exception")
    };
    assert!(
        event
            .attributes
            .iter()
            .any(|attr| attr.key.as_str() == "exception.type"
                && attr.value.to_string() == "Exception")
    );
}

#[rstest]
#[case::success_only("success_callback", "{}", StatusCode::UNAUTHORIZED)]
#[case::failure_only("failure_callback", "{}", StatusCode::UNAUTHORIZED)]
#[case::deferred("success_callback", "{", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn legacy_event_only(
    #[case] list: &str,
    #[case] data: &'static str,
    #[case] status: StatusCode,
) {
    let spans = legacy_denial(list, data, None, status).await;
    let [server] = spans.as_slice() else {
        panic!("event-only registration must not emit a failure child")
    };
    assert_eq!(server.status, Status::error(""));
    assert!(server.events.events.is_empty());
    assert!(
        server
            .attributes
            .contains(&KeyValue::new("error.type", "ProxyException"))
    );
    assert!(
        server
            .attributes
            .contains(&KeyValue::new("error.code", status.as_str().to_owned()))
    );
    assert!(server.attributes.contains(&KeyValue::new(
        "http.response.status_code",
        i64::from(status.as_u16())
    )));
}

#[rstest]
#[case::attributed("", "litellm_proxy")]
#[case::existing("openai", "openai")]
#[tokio::test]
async fn legacy_budget_provider(#[case] provider: &'static str, #[case] expected: &'static str) {
    let spans = legacy_denial(
        "callbacks",
        r#"{"model":"tracing-chat"}"#,
        Some(OverBudget(provider)),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let [child, server] = spans.as_slice() else {
        panic!("expected the failure child and its legacy parent")
    };
    assert_eq!(child.name, FAILED_REQUEST_SPAN_NAME);
    assert!(
        server
            .attributes
            .contains(&KeyValue::new("error.type", "BudgetExceededError"))
    );
    assert!(
        server
            .attributes
            .contains(&KeyValue::new("error.code", "422"))
    );
    assert!(
        server
            .attributes
            .contains(&KeyValue::new("error.llm_provider", expected))
    );
    assert!(!format!("{spans:?}").contains("private budget details"));
}
