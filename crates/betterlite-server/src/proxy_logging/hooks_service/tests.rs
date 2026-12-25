#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;
use tokio::time::sleep;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

use super::{HooksServiceError, assemble, install_hooks};
use crate::app::callbacks::start;
use crate::app::tests::started_state;
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn,
    ProxyCallback, RequestHooks, StreamingHooks,
};
use crate::proxy_logging::state::{CallbackEntry, FailureCall, route_hooks};
use crate::proxy_logging::stream_guardrails::error::StreamPartsError;
use crate::proxy_logging::stream_guardrails::stream_parts;
use crate::proxy_logging::testing::stub_callback;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

const CONFIG: &str = "guardrails:\n  - guardrail_name: filter\n    litellm_params: {guardrail: litellm_content_filter, mode: pre_call, blocked_words: [{keyword: forbidden, action: BLOCK}]}\n";
const FORBIDDEN: &str = r#"{"model":"g","messages":[{"role":"user","content":"this is forbidden"}],"guardrails":["filter"]}"#;
const ALLOWED: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"allowed"}],"guardrails":["filter"]}"#;
const NO_CACHE: &str = r#"{"model":"g","cache":{"no-cache":true}}"#;
const NO_CACHE_DETAIL: &str =
    "Not allowed to set no-cache as a cache control. Contact admin to change permissions.";
const PLAIN: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#;
const PLAIN_KEY: &str = r#"{"api_key":"sk-test"}"#;
const TTL_ONLY_KEY: &str = r#"{"api_key":"sk-test","allowed_cache_controls":["ttl"]}"#;
const GUARDRAIL_REQUESTS: &str = "litellm_guardrail_requests_total";
const SLOW_CLASS: &str = "SlowProxyHook";

// a proxy hook that sleeps past the walk's 10 ms service event threshold and counts its failure calls
#[derive(Default)]
struct SlowHook {
    failures: AtomicUsize,
}

#[async_trait]
impl ProxyCallback for SlowHook {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: false,
                failure: true,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: false,
            },
        }
    }

    fn class_name(&self) -> &str {
        SLOW_CLASS
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        _data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        sleep(Duration::from_millis(20)).await;
        Ok(PreCallReturn::Unchanged)
    }

    async fn post_call_failure(
        &self,
        _request_data: &mut JsonMap,
        _original_exception: &ProxyHookError,
        _user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        self.failures.fetch_add(1, Ordering::SeqCst);
        Ok(FailureReply::Original)
    }
}

// the call_type of every proxy_pre_call service event the pipeline's TracingSink writes
#[derive(Clone, Default)]
struct PreCallEvents(Arc<Mutex<Vec<String>>>);

impl PreCallEvents {
    fn call_types(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Default)]
struct EventFields {
    message: String,
    service: String,
    call_type: String,
}

impl Visit for EventFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "service" {
            value.clone_into(&mut self.service);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
        if field.name() == "call_type" {
            self.call_type = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for PreCallEvents {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let mut fields = EventFields::default();
        event.record(&mut fields);
        if fields.message == "service event" && fields.service == "proxy_pre_call" {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(fields.call_type);
        }
    }
}

fn capture() -> (PreCallEvents, DefaultGuard) {
    let events = PreCallEvents::default();
    let guard = set_default(registry().with(events.clone()));
    (events, guard)
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let parsed: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(parsed)).unwrap()
}

fn request(wire: &str) -> JsonMap {
    serde_json::from_str(wire).unwrap()
}

// B8610's in-memory application holding the content filter, before startup ran
async fn guarded() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .unwrap();
    let state = started_state(&config).await;
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    state
}

// the same application after app::callbacks::start, the step that installs the hooks service
async fn serving() -> Arc<ServerState> {
    let state = guarded().await;
    start(&state).await.unwrap();
    state
}

fn register(state: &ServerState, callback: Arc<dyn ProxyCallback>) {
    state
        .shared
        .proxy_logging
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(CallbackEntry::Built(callback));
}

async fn pre_call(
    state: &ServerState,
    fields: &str,
    wire: &str,
) -> Result<Option<JsonMap>, ProxyHookError> {
    route_hooks::pre_call_hook(
        &state.shared.proxy_logging,
        &key(fields),
        Some(request(wire)),
        HookCallType::Known(CallType::Acompletion),
        EndpointType::Generic,
    )
    .await
}

fn assert_blocked(outcome: Result<Option<JsonMap>, ProxyHookError>) {
    let Err(ProxyHookError::Http { status, detail }) = outcome else {
        panic!("the forbidden word blocks the request");
    };
    assert_eq!(status, 400_u16);
    assert!(
        detail.contains("Content blocked: keyword 'forbidden' detected"),
        "unexpected block detail: {detail}"
    );
}

#[tokio::test]
async fn hooks_service_pre_call_blocks_the_guardrail_s_word() {
    let state = serving().await;
    assert_blocked(pre_call(&state, PLAIN_KEY, FORBIDDEN).await);
}

#[tokio::test]
async fn hooks_service_pre_call_records_the_applied_guardrail() {
    let state = serving().await;
    let answered = pre_call(&state, PLAIN_KEY, ALLOWED).await.unwrap().unwrap();
    // the unified guardrail opens litellm_metadata from the key first (_ensure_litellm_metadata), so the name lands there
    let applied = answered
        .get("litellm_metadata")
        .and_then(|metadata| metadata.get("applied_guardrails"));
    let expected = JsonValue::Array(vec![JsonValue::String("filter".to_owned())]);
    assert_eq!(applied, Some(&expected));
}

#[tokio::test]
async fn hooks_service_cache_control_refuses_no_cache_without_permission() {
    let state = serving().await;
    let refused = pre_call(&state, TTL_ONLY_KEY, NO_CACHE).await;
    assert_eq!(
        refused,
        Err(ProxyHookError::Http {
            status: 403_u16,
            detail: NO_CACHE_DETAIL.to_owned(),
        })
    );
}

#[tokio::test]
async fn hooks_service_failure_hook_runs_once() {
    let state = serving().await;
    let slow = Arc::new(SlowHook::default());
    register(&state, Arc::<SlowHook>::clone(&slow));
    let mut data = request(ALLOWED);
    let failure = ProxyHookError::Other("boom".to_owned());
    let principal = key(PLAIN_KEY);
    let answered = route_hooks::post_call_failure_hook(
        &state.shared.proxy_logging,
        FailureCall {
            request_data: &mut data,
            error: &failure,
            auth: &principal,
            key: FailureKey {
                request_route: None,
                team_id: None,
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: None,
            traceback: None,
            logging: None,
        },
    )
    .await;
    assert_eq!(answered, None);
    assert_eq!(slow.failures.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn hooks_service_absent_answers_the_request_unchanged() {
    let state = guarded().await;
    let answered = pre_call(&state, PLAIN_KEY, FORBIDDEN).await.unwrap();
    assert_eq!(answered, Some(request(FORBIDDEN)));
    assert!(stream_parts(&state.shared.proxy_logging).is_none());
}

#[tokio::test]
async fn hooks_service_stream_parts_share_the_hooks_pipelines() {
    let state = serving().await;
    let assembled = assemble(&state).await.unwrap();
    assert!(Arc::ptr_eq(
        &assembled.hooks.pipelines,
        &assembled.stream.pipelines
    ));
    assert!(Arc::ptr_eq(
        &assembled.hooks.execution,
        &assembled.stream.pipelines.hooks
    ));
    assert!(stream_parts(&state.shared.proxy_logging).is_some());
    let again = install_hooks(&state).await;
    assert!(matches!(
        again,
        Err(HooksServiceError::StreamParts(
            StreamPartsError::AlreadyInstalled
        ))
    ));
    assert_blocked(pre_call(&state, PLAIN_KEY, FORBIDDEN).await);
}

#[rstest]
#[case::listed(true, Some(1))]
#[case::unlisted(false, None)]
#[tokio::test]
async fn hooks_service_metrics_follow_the_listed_prometheus_logger(
    #[case] listed: bool,
    #[case] expected: Option<usize>,
) {
    let state = serving().await;
    if listed {
        register(&state, stub_callback("PrometheusLogger"));
    }
    assert_blocked(pre_call(&state, PLAIN_KEY, FORBIDDEN).await);
    let series = state
        .shared
        .prometheus_registry
        .get(GUARDRAIL_REQUESTS)
        .map(|metric| metric.series_in_use_order().len());
    assert_eq!(series, expected);
}

#[tokio::test]
async fn hooks_service_service_events_queue_a_slow_pre_call_hook() {
    let state = serving().await;
    register(&state, Arc::new(SlowHook::default()));
    let (events, _guard) = capture();
    let answered = pre_call(&state, PLAIN_KEY, PLAIN).await.unwrap();
    assert!(answered.is_some());
    Slot::wiring(&state).unwrap().pipeline.stop().await;
    let slow: Vec<String> = events
        .call_types()
        .into_iter()
        .filter(|call_type| call_type == SLOW_CLASS)
        .collect();
    assert_eq!(slow, [SLOW_CLASS]);
}
