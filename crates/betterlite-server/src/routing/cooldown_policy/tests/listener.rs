use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::exporter_options::redaction::ResponseStamp;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::deployment::DeploymentFailureListener;
use betterlite_logging::logging_failure::handlers::{SyncFailureJob, async_failure_handler};
use betterlite_logging::logging_failure::{
    FailureCall, FailureClock, FailureDeps, FailurePayloadInput, FailurePayloadSource,
    FailureRecord, FailureReport, SyncAdmission, SyncFailureExecutor,
};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::keys::usage_keys;
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;

use crate::routes::tests::state_for;
use crate::routing::cooldown_policy::listener::RouterFailures;
use crate::state::ServerState;

// two deployments in one group, so a failure of one leaves the other to serve and the decision may cool it
pub(crate) const TWO_DEPLOYMENTS: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-a\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      tpm: 1000\n  - model_name: chat\n    model_info:\n      id: dep-b\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  allowed_fails: 0\n";

pub(crate) const STAMPED: &str = r#"{"acompletion": true, "metadata": {"model_group": "chat", "deployment": "openai/gpt-4o"}, "model_info": {"id": "dep-a"}}"#;

pub(crate) fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00")
        .unwrap()
        .with_timezone(&Utc)
}

pub(crate) fn routed_state(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn logging_state(litellm_params: JsonObject, redactor: &Redactor) -> LoggingState {
    let init = LoggingInit {
        model: "chat".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap(),
        litellm_call_id: "call-1".to_owned(),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params,
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

struct NoPayload;

impl FailurePayloadSource for NoPayload {
    fn build(&self, _input: FailurePayloadInput<'_>) -> Option<StandardLoggingPayload> {
        None
    }
}

struct FixedClock;

impl FailureClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00").unwrap()
    }
}

struct Refusing;

impl SyncFailureExecutor for Refusing {
    fn enqueue_sync_failure(&self, _job: SyncFailureJob) -> SyncAdmission {
        SyncAdmission::Rejected
    }
}

// the failure dependencies the server hands the logging failure handlers, with nothing but the router listener
fn deps<'deps>(
    redactor: &'deps Redactor,
    listeners: &'deps [Arc<dyn DeploymentFailureListener>],
) -> FailureDeps<'deps> {
    FailureDeps {
        redactor,
        payloads: &NoPayload,
        clock: &FixedClock,
        executor: &Refusing,
        baseline: None,
        flush: None,
        special_listeners: &[],
        deployment_listeners: listeners,
        counters: Vec::new(),
        excluded_fields: &[],
        stamp: ResponseStamp {
            id: "chatcmpl-test".to_owned(),
            created: 0,
        },
        privacy: Settings::default(),
    }
}

// a failed call's async failure handler, with the router listener the server registers
async fn fail(state: &ServerState, params: &str, exception: ExceptionFacts) {
    let mut failures = RouterFailures::of_server(state).unwrap();
    failures.clock = fixed_now;
    let listeners: Vec<Arc<dyn DeploymentFailureListener>> = vec![Arc::new(failures)];
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let registry = RwLock::new(CallbackRegistry::new(10));
    let callbacks = FailureCallbacks {
        registry: &registry,
        dynamic: None,
    };
    let mut logging = logging_state(object(params), &redactor);
    let mut record = FailureRecord::default();
    let mut context = CorrelationContext::default();
    let report = FailureReport {
        exception: Arc::new(exception),
        traceback: String::new(),
        start_time: None,
        end_time: None,
    };
    let mut call = FailureCall {
        state: &mut logging,
        record: &mut record,
        context: &mut context,
    };
    async_failure_handler(&mut call, &report, &callbacks, &deps(&redactor, &listeners)).await;
}

fn both() -> Vec<String> {
    vec!["dep-a".to_owned(), "dep-b".to_owned()]
}

#[tokio::test]
async fn a_rate_limited_failure_counts_a_minute_failure_and_cools_the_deployment() {
    let state = routed_state(TWO_DEPLOYMENTS);
    let exception = failure_facts("RateLimitError", "slow down".to_owned(), Some(429));
    fail(&state, STAMPED, exception).await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-a"), 1);
    assert_eq!(runtime.counters.failures_for_minute("dep-b"), 0);
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&both()).unwrap(),
        vec!["dep-a".to_owned()]
    );
    let rpm = usage_keys("dep-a", "openai/gpt-4o", fixed_now()).rpm;
    assert_eq!(runtime.counters.read(&rpm), Some(1));
}

#[tokio::test]
async fn a_retry_after_response_header_sets_the_cooldown_time() {
    let state = routed_state(TWO_DEPLOYMENTS);
    let mut exception = failure_facts("AuthenticationError", "bad key".to_owned(), Some(401));
    exception.response_headers = Some(IndexMap::from([(
        "retry-after".to_owned(),
        "30".to_owned(),
    )]));
    fail(&state, STAMPED, exception).await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&both()).unwrap(),
        vec!["dep-a".to_owned()]
    );
    let shortest = runtime
        .cooldowns
        .local_min_cooldown(&["dep-a".to_owned()])
        .unwrap();
    assert_eq!(shortest.to_bits(), 30.0_f64.to_bits());
}

#[tokio::test]
async fn a_failure_without_a_picked_deployment_cools_nothing() {
    let state = routed_state(TWO_DEPLOYMENTS);
    let exception = failure_facts("RateLimitError", "slow down".to_owned(), Some(429));
    fail(
        &state,
        r#"{"acompletion": true, "metadata": {"model_group": "chat"}}"#,
        exception,
    )
    .await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-a"), 0);
    assert!(
        runtime
            .cooldowns
            .local_cooling_ids(&both())
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_listener_exists_only_with_the_routing_runtime() {
    let state = routed_state(TWO_DEPLOYMENTS);
    assert!(RouterFailures::of_server(&state).is_some());
    let mut bare = Arc::try_unwrap(state).ok().unwrap();
    bare.token_limits = None;
    assert!(RouterFailures::of_server(&bare).is_none());
}
