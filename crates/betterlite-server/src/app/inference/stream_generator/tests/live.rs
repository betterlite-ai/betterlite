use std::collections::BTreeSet;
use std::future::ready;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use tokio_util::task::TaskTracker;

use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::hook::FailureHook;
use crate::failure_hook::ports::{
    BudgetAlertKind, CallInfo, Clock, DeploymentCatalog, FailureLogging, FailureService,
    FailureTokenCounter, ListedDeployment, LoggingFactory, RouteCallTypes, ServiceLogging,
    SlackAlert, SlackAlerting, TokenCountError, UsageCache,
};
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
    PipelineGuardrailLookup, PipelineUnifiedHooks, StepGuardrail,
};
use crate::guardrails::pipeline_slots::deferral::DeferralContext;
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks, StreamingSupport};
use crate::guardrails::post_call_hooks::PostCallServices;
use crate::guardrails::post_call_hooks::chunk::{
    A2aText, StreamTranslation, StreamTranslationSource,
};
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::AlertHooks;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::adapters::LiveProxyHooks;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;

const UNUSED: &str = "a chunk from a callback that is no guardrail never reaches this port";

// Every port behind LiveProxyHooks that a plain callback's chunk hook never touches
struct Unused;

impl PipelineGuardrailLookup for Unused {
    fn find(&self, _guardrail_name: &str) -> Option<Arc<dyn PipelineGuardrail>> {
        None
    }
}

impl PipelineUnifiedHooks for Unused {
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        _call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(Err(GuardrailFailure::Other(UNUSED.to_owned()))))
    }

    fn run_post_call_success<'scope, 'call>(
        &'scope self,
        _guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        _request: HookRequest<'call>,
        _response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call,
    {
        let untouched: Option<GuardrailValue> = None;
        Box::pin(async move { Ok(untouched) })
    }
}

impl OwnGuardrailHooks for Unused {
    fn pre_call<'hook>(
        &'hook self,
        _call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(ready(Err(GuardrailFailure::Other(UNUSED.to_owned()))))
    }

    fn post_call_success<'hook>(
        &'hook self,
        _call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(ready(Err(GuardrailFailure::Other(UNUSED.to_owned()))))
    }
}

#[async_trait]
impl UnifiedHooks for Unused {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Err(ProxyHookError::Other(UNUSED.to_owned()))
    }
}

impl GuardrailBalancer for Unused {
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

impl GuardrailBases for Unused {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

impl InvocationClock for Unused {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

impl DeferralContext for Unused {
    fn resolved_policy_guardrails(&self, _policy_name: &str) -> Vec<String> {
        Vec::new()
    }

    fn standalone_pre_call_guardrails(&self, _data: &JsonMap) -> BTreeSet<String> {
        BTreeSet::new()
    }
}

impl PipelineCallbacks for Unused {
    fn find_guardrail_callback(&self, _guardrail_name: &str) -> Option<StreamingSupport> {
        None
    }
}

impl A2aText for Unused {
    fn extract_text(&self, _response: &JsonObject) -> Result<String, ProxyHookError> {
        Err(ProxyHookError::Other(UNUSED.to_owned()))
    }
}

impl StreamTranslationSource for Unused {
    fn translation(&self, _user_api_key_dict: &UserAPIKeyAuth) -> StreamTranslation {
        StreamTranslation::Absent
    }
}

impl AlertHooks for Unused {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

impl LoggingFactory for Unused {
    fn create_logging(
        &self,
        _: &str,
        _: &str,
        _: &JsonMap,
    ) -> Result<Arc<dyn FailureLogging>, LoggingStateError> {
        Err(LoggingStateError::FieldType { field: UNUSED })
    }
}

impl DeploymentCatalog for Unused {
    fn get_model_list(&self, _: &str, _: Option<&str>) -> Vec<ListedDeployment> {
        Vec::new()
    }
}

impl RouteCallTypes for Unused {
    fn call_types_for(&self, _: &str) -> Option<Vec<CallType>> {
        None
    }
}

impl Clock for Unused {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::UNIX_EPOCH.fixed_offset()
    }
}

#[async_trait]
impl FailureTokenCounter for Unused {
    async fn count_text(&self, _: &str, _: &str) -> Result<i64, TokenCountError> {
        Err(TokenCountError)
    }

    async fn count_messages(&self, _: &str, _: &[JsonValue]) -> Result<i64, TokenCountError> {
        Err(TokenCountError)
    }
}

#[async_trait]
impl UsageCache for Unused {
    async fn set_local(&self, _: &str, _: &str, _: Duration) {}
}

#[async_trait]
impl ServiceLogging for Unused {
    async fn async_service_failure_hook(&self, _: FailureService, _: Duration, _: &str, _: &str) {}
}

#[async_trait]
impl SlackAlerting for Unused {
    fn alerting_configured(&self) -> bool {
        false
    }

    async fn failed_tracking_alert(&self, _: &str, _: &str) {}

    async fn budget_alerts(&self, _: BudgetAlertKind, _: &CallInfo) {}

    async fn send_alert(&self, _: SlackAlert<'_>) {}

    async fn response_taking_too_long(&self, _: Option<JsonMap>) {}
}

fn failure_hook() -> FailureHook {
    let alerts = ProxyAlerts {
        alerting: None,
        alert_types: Vec::new(),
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::new(Unused),
        slack: Arc::new(Unused),
        email: None,
        service_logging: Arc::new(Unused),
        sentry: None,
        redactor: None,
        clock: Arc::new(Unused),
        tasks: TaskTracker::new(),
    };
    FailureHook {
        alerts: Arc::new(alerts),
        logging_factory: Arc::new(Unused),
        token_counter: Arc::new(Unused),
        deployments: Arc::new(Unused),
        route_call_types: Arc::new(Unused),
        new_call_id: Arc::new(|| String::from("call-1")),
        log_client_error_tracebacks: false,
    }
}

fn hook_execution() -> HookExecution {
    HookExecution {
        unified: Arc::new(Unused),
        balancer: Arc::new(Unused),
        bases: Arc::new(Unused),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpans),
        clock: Arc::new(Unused),
    }
}

// The proxy's own hooks service, whose per-chunk hook runs B8394's post_call_streaming_chunk
pub(super) fn live_hooks() -> LiveProxyHooks {
    let execution = Arc::new(hook_execution());
    let executor = PipelineExecutor {
        lookup: Arc::new(Unused),
        unified: Arc::new(Unused),
        own_hooks: Arc::new(Unused),
        pre_call_token: PreCallToken("stream".to_owned()),
        record_applied: |_data: &mut RequestData, _guardrail_name: &str| {},
    };
    let pipelines = Arc::new(PipelineExecution {
        executor: Arc::new(executor),
        hooks: Arc::clone(&execution),
        tool_calls: Arc::new(CallerToolCallStore {
            store: Arc::new(ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap()),
            master_key: false,
        }),
    });
    let post_call = PostCallServices {
        pipelines: Arc::clone(&pipelines),
        deferral: Arc::new(Unused),
        deployments: None,
        pipeline_callbacks: Arc::new(Unused),
        a2a_text: Arc::new(Unused),
        stream_translation: Arc::new(Unused),
    };
    let pre_call = PreCallHook::new(
        pipelines,
        Arc::clone(&execution),
        Arc::new(Unused),
        None,
        Arc::new(CallbackCache::default()),
    );
    LiveProxyHooks {
        pre_call: Arc::new(pre_call),
        execution,
        post_call: Arc::new(post_call),
        failure: Arc::new(failure_hook()),
    }
}
