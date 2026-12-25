use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use http::Request;
use http::request::Parts;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::walk::ports::AlertHooks;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::state::CallbackEntry;
use crate::proxy_router::router::ProxyRouter;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::shared::SharedCli;

pub(super) const BLOCKED_DETAIL: &str = "the test guardrail blocked the request";
pub(super) const TWO_MODELS: &str = "model_list:\n  - {model_name: first, litellm_params: {model: openai/up-first, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key}}\n  - {model_name: second, litellm_params: {model: openai/up-second, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key}}\n";

pub(super) fn key(wire: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(wire).expect("the key fixture parses");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture builds")
}

pub(super) fn data(wire: &str) -> JsonMap {
    serde_json::from_str(wire).expect("the request fixture parses")
}

pub(super) fn parts() -> Parts {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .body(())
        .expect("the request builds");
    request.into_parts().0
}

// a server over the given config, with the startup router left empty as the binary leaves it
pub(super) fn server_state(yaml: &str) -> Arc<ServerState> {
    cli_server_state(yaml, SharedCli::default())
}

// the same server with the --model quick start's values that the lifespan hands over
pub(super) fn cli_server_state(yaml: &str, cli: SharedCli) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .expect("the config loads");
    let executor =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(7)).expect("the executor");
    let mut state_shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    state_shared.cli = cli;
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(state_shared),
    ))
}

// the router the server's config builds, for the checks that read a live router
pub(super) fn config_router(state: &ServerState) -> Arc<ProxyRouter> {
    let built = ProxyRouter::build(RouterParts::from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    ))
    .expect("the config router builds");
    Arc::new(built)
}

struct NoPipelines;

#[async_trait]
impl PreCallPipelines for NoPipelines {
    async fn execute(&self, _call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }
}

struct UnchangedUnified;

#[async_trait]
impl UnifiedHooks for UnchangedUnified {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

struct Unbalanced;

impl GuardrailBalancer for Unbalanced {
    fn should_use_load_balancing(&self, _guardrail_name: &str) -> bool {
        false
    }

    fn available_guardrail(
        &self,
        guardrail_name: &str,
    ) -> Result<Arc<dyn ProxyCallback>, BalanceError> {
        Err(BalanceError::NoCallback {
            guardrail_name: guardrail_name.to_owned(),
        })
    }
}

struct Baseless;

impl GuardrailBases for Baseless {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct DroppedSpans;

impl GuardrailSpanSink for DroppedSpans {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct EpochClock;

impl InvocationClock for EpochClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct SilentAlerts;

impl AlertHooks for SilentAlerts {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

// installs a PreCallHook and the given guardrail into the server's logging, as the proxy's startup does
pub(super) fn install_guardrail(state: &ServerState, guardrail: TestGuardrail) {
    let execution = Arc::new(HookExecution {
        unified: Arc::new(UnchangedUnified),
        balancer: Arc::new(Unbalanced),
        bases: Arc::new(Baseless),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(DroppedSpans),
        clock: Arc::new(EpochClock),
    });
    let hook = Arc::new(PreCallHook::new(
        Arc::new(NoPipelines),
        execution,
        Arc::new(SilentAlerts),
        None,
        Arc::new(CallbackCache::default()),
    ));
    let logging = &state.shared.proxy_logging;
    *logging
        .pre_call
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    logging
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(CallbackEntry::Built(Arc::new(guardrail)));
}

// a pre_call guardrail that refuses every request, or answers 429 to requests for one model group
pub(super) enum TestGuardrail {
    Block,
    LimitModel(&'static str),
}

#[async_trait]
impl ProxyCallback for TestGuardrail {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "TestGuardrail"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        true
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self)
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        match self {
            Self::Block => Err(ProxyHookError::Http {
                status: 400_u16,
                detail: BLOCKED_DETAIL.to_owned(),
            }),
            Self::LimitModel(limited) => {
                if data.get("model").and_then(JsonValue::as_str) != Some(*limited) {
                    return Ok(PreCallReturn::Unchanged);
                }
                Err(ProxyHookError::Proxy(Box::new(ProxyException::new(
                    ProxyExceptionInit {
                        message: String::from("the test limiter refused the model group"),
                        error_type: String::from("throttling_error"),
                        param: None,
                        code: ExceptionCode::Status(429_i64),
                        headers: BTreeMap::new(),
                        openai_code: None,
                        provider_specific_fields: BTreeMap::new(),
                    },
                ))))
            }
        }
    }
}

impl GuardrailCallback for TestGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some("test-guardrail")
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        Ok(true)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}
