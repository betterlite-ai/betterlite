use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::local_ttl_cache::Settings as LocalTtlSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::proxy_error as hook_error;
use futures_util::future::BoxFuture;

use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::guardrails::bedrock_passthrough::text_paths::SkipFlags;
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn,
    ProxyCallback, RequestHooks, StreamingHooks,
};
use crate::guardrails::chat_guardrail_translation::rewrites::error::RewriteError;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::ChunkAssembler;
use crate::guardrails::chat_guardrail_translation::rewrites::response::ChatResponse;
use crate::guardrails::hook_execution::during_call::during_call_hook as run_during_call;
use crate::guardrails::hook_execution::execute::{
    BalanceError, CallContext, GuardrailBalancer, GuardrailBases, GuardrailHook, HookAnswer,
    HookExecution, UnifiedCall, UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::guardrails::pre_call_hook::walk::ports::{AlertHooks, PreCallMode, PreCallRequest};
use crate::guardrails::responses_translation::block_events::BlockStamp;
use crate::guardrails::unified_chat::stamps::StampSource;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::entries::{RegistryConfig, build_registry};
use crate::guardrails::unified_guardrail::hooks::{
    GuardrailSkipDefaults, GuardrailToRun, HookRequest, InputCall, UnifiedGuardrailHooks,
};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::{CallbackEntry, ProxyLogging, callbacks, route_hooks};
use crate::proxy_logging::stream_guardrails::CallbackContract;
use crate::proxy_logging::testing;

type UnifiedProbeHooks =
    UnifiedGuardrailHooks<FixedStamp, NoAssembler, NoHook, MetadataGuardrailRecorder>;

struct TestHooks {
    pre_call: Arc<PreCallHook>,
    execution: Arc<HookExecution>,
}

impl ProxyHooks for TestHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        let PreCall {
            key,
            data,
            call_type,
            endpoint_type,
            callbacks,
        } = call;
        let request = PreCallRequest {
            call_type,
            mode: PreCallMode::Full,
            endpoint_type,
            logging: None,
        };
        Box::pin(self.pre_call.run(Some(key), data, callbacks, request))
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(run_during(&self.execution, call))
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        let answer: Result<JsonValue, ProxyHookError> = Ok(call.response);
        Box::pin(ready(answer))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        _input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        Box::pin(ready(Option::<HttpException>::None))
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(ready(BTreeMap::<String, String>::new()))
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.pre_call.set_prompt_templates(templates);
    }
}

async fn run_during(execution: &HookExecution, call: DuringCall<'_>) -> Result<(), ProxyHookError> {
    let context = CallContext {
        user_api_key_dict: Some(call.key),
        call_type: call.call_type,
    };
    run_during_call(execution, call.capabilities, call.data, context).await
}

struct NoPipelines;

#[async_trait]
impl PreCallPipelines for NoPipelines {
    async fn execute(&self, _call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }
}

struct NoUnified;

#[async_trait]
impl UnifiedHooks for NoUnified {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

struct NoBalancer;

impl GuardrailBalancer for NoBalancer {
    fn should_use_load_balancing(&self, _guardrail_name: &str) -> bool {
        false
    }

    fn available_guardrail(
        &self,
        guardrail_name: &str,
    ) -> Result<Arc<dyn ProxyCallback>, BalanceError> {
        Err(BalanceError::NoCallback {
            guardrail_name: String::from(guardrail_name),
        })
    }
}

struct NoBases;

impl GuardrailBases for NoBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct NoSink;

impl GuardrailSpanSink for NoSink {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct FixedClock;

impl InvocationClock for FixedClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct NoAlerts;

impl AlertHooks for NoAlerts {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

#[derive(Default)]
struct RecordingCallback {
    pre_seen: Mutex<Vec<HookCallType>>,
    moderation_seen: Mutex<Option<HookCallType>>,
}

impl RecordingCallback {
    fn pre_calls(&self) -> Vec<HookCallType> {
        self.pre_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn moderation(&self) -> Option<HookCallType> {
        *self
            .moderation_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl ProxyCallback for RecordingCallback {
    fn overrides(&self) -> HookOverrides {
        hook_overrides(
            false,
            RequestHooks {
                pre_call: true,
                moderation: true,
            },
        )
    }

    fn class_name(&self) -> &str {
        "recording-callback"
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
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let seen = &self.pre_seen;
        let unchanged = PreCallReturn::Unchanged;
        Ok(record(seen, call_type, unchanged))
    }

    async fn moderation(
        &self,
        _data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        call_type: HookCallType,
    ) -> Result<(), ProxyHookError> {
        let mut seen = self
            .moderation_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *seen = Some(call_type);
        Ok(())
    }
}

fn hook_overrides(apply_guardrail: bool, request: RequestHooks) -> HookOverrides {
    HookOverrides {
        apply_guardrail,
        filter_listed_models: false,
        request,
        post_call: PostCallHooks::default(),
        headers: HeaderHooks::default(),
        streaming: StreamingHooks::default(),
    }
}

fn record<T>(seen: &Mutex<Vec<HookCallType>>, call_type: HookCallType, answer: T) -> T {
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(call_type);
    answer
}

#[derive(Default)]
struct ProbeCallback {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ProxyCallback for ProbeCallback {
    fn overrides(&self) -> HookOverrides {
        hook_overrides(true, RequestHooks::default())
    }

    fn class_name(&self) -> &str {
        "unmapped-probe"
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
        Some(self)
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> BoxFuture<'call, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut masked = inputs;
            masked.texts = masked
                .texts
                .map(|texts| texts.iter().map(|_text| String::from("[masked]")).collect());
            Ok(masked)
        })
    }
}

impl GuardrailCallback for ProbeCallback {
    fn guardrail_name(&self) -> Option<&str> {
        Some("unmapped-probe")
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

struct UnifiedAdapter {
    hooks: UnifiedProbeHooks,
    callback: Arc<dyn ProxyCallback>,
    base: Arc<GuardrailBase>,
}

impl UnifiedAdapter {
    async fn run_input(
        &self,
        hook: &GuardrailHook,
        run: &GuardrailToRun<CallbackContract>,
        request: HookRequest<'_>,
        call_type: HookCallType,
    ) -> Result<HookAnswer, ProxyHookError> {
        let call = InputCall {
            guardrail: Some(run),
            request,
            call_type,
        };
        match hook {
            GuardrailHook::PreCall => {
                self.hooks
                    .pre_call(call)
                    .await
                    .map_err(|failure| hook_error(&failure))?;
                Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
            }
            GuardrailHook::DuringCall => {
                self.hooks
                    .moderation(call)
                    .await
                    .map_err(|failure| hook_error(&failure))?;
                Ok(HookAnswer::DuringCall)
            }
            GuardrailHook::PostCall(_) => Err(ProxyHookError::Other(String::from(
                "the test unified hook handles only pre-call and during-call",
            ))),
        }
    }
}

#[async_trait]
impl UnifiedHooks for UnifiedAdapter {
    async fn run(&self, call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        let UnifiedCall {
            hook,
            data: request_data,
            context,
            ..
        } = call;
        let original = guardrail_data(request_data)?;
        let mut data = original.clone();
        let user_api_key_dict: BTreeMap<String, GuardrailValue> = BTreeMap::new();
        let key_principal = principal();
        let run = GuardrailToRun {
            guardrail: Arc::new(CallbackContract(Arc::clone(&self.callback))),
            base: Arc::clone(&self.base),
            skip_flags: GuardrailSkipFlags::default(),
        };
        let request = HookRequest {
            data: &mut data,
            user_api_key_dict: &user_api_key_dict,
            principal: &key_principal,
            logging_obj: None,
            logging_call_type: None,
        };
        let answer = self
            .run_input(&hook, &run, request, context.call_type)
            .await?;
        if data != original {
            *request_data = json_data(data)?;
        }
        Ok(answer)
    }
}

#[derive(Clone)]
struct FixedStamp;

impl StampSource for FixedStamp {
    fn stamp(&self) -> BlockStamp {
        BlockStamp {
            response_id: String::from("resp_fixed"),
            message_id: String::from("msg_fixed"),
            created_at: 1234_i64,
        }
    }
}

#[derive(Clone)]
struct NoAssembler;

impl ChunkAssembler for NoAssembler {
    fn assemble(
        &self,
        _chunks: &[Object],
    ) -> impl Future<Output = Result<ChatResponse, RewriteError>> + Send {
        ready(Err(RewriteError::NoStreamChoices))
    }
}

#[derive(Clone)]
struct NoHook;

impl PostCallSuccessHook for NoHook {
    type Error = Infallible;

    fn post_call_success_hook(
        &self,
        _data: &BTreeMap<String, GuardrailValue>,
        _user_api_key_dict: &BTreeMap<String, GuardrailValue>,
        response: GuardrailValue,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Error>> + Send {
        ready(Ok(response))
    }
}

fn guardrail_parts(unified: Arc<dyn UnifiedHooks>) -> (Arc<PreCallHook>, Arc<HookExecution>) {
    let balancer: Arc<dyn GuardrailBalancer> = Arc::new(NoBalancer);
    let bases: Arc<dyn GuardrailBases> = Arc::new(NoBases);
    let sink: Arc<dyn GuardrailSpanSink + Send + Sync> = Arc::new(NoSink);
    let clock: Arc<dyn InvocationClock> = Arc::new(FixedClock);
    let execution = Arc::new(HookExecution {
        unified,
        balancer,
        bases,
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink,
        clock,
    });
    let pipelines: Arc<dyn PreCallPipelines> = Arc::new(NoPipelines);
    let alerts: Arc<dyn AlertHooks> = Arc::new(NoAlerts);
    let cache: Arc<CallbackCache> = Arc::new(CallbackCache::default());
    let pre_call = Arc::new(PreCallHook::new(
        pipelines,
        Arc::clone(&execution),
        alerts,
        None,
        cache,
    ));
    (pre_call, execution)
}

fn install_hooks(
    logging: &ProxyLogging,
    pre_call: Arc<PreCallHook>,
    execution: Arc<HookExecution>,
) {
    let hooks: Arc<dyn ProxyHooks> = Arc::new(TestHooks {
        pre_call,
        execution,
    });
    callbacks::install_hooks_service(logging, hooks);
}

fn add_callback(logging: &ProxyLogging, callback: Arc<dyn ProxyCallback>) {
    logging
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(CallbackEntry::Built(callback));
}

fn auth(wire: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(wire).expect("the auth fixture parses");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the auth fixture builds")
}

fn data(wire: &str) -> JsonMap {
    serde_json::from_str(wire).expect("the request fixture parses")
}

fn principal() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#)
        .expect("the principal fixture parses")
}

fn guardrail_data(data: &JsonMap) -> Result<BTreeMap<String, GuardrailValue>, ProxyHookError> {
    serde_json::from_value(JsonValue::Object(data.clone()))
        .map_err(|error| ProxyHookError::Other(error.to_string()))
}

fn json_data(data: BTreeMap<String, GuardrailValue>) -> Result<JsonMap, ProxyHookError> {
    let value = serde_json::to_value(GuardrailValue::Object(data))
        .map_err(|error| ProxyHookError::Other(error.to_string()))?;
    match value {
        JsonValue::Object(fields) => Ok(fields),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Err(ProxyHookError::Other(String::from(
            "the unified adapter wrote a non-object request body",
        ))),
    }
}

fn unified_hooks() -> UnifiedProbeHooks {
    let diagnostics = Diagnostics {
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds")),
        emit: Arc::new(|_event| {}),
    };
    let cache = DualLocalCache::new(
        None,
        None,
        &LocalTtlSettings::default(),
        Arc::new(|| 0.0_f64),
        diagnostics,
    );
    let registry = build_registry(&RegistryConfig {
        stamps: FixedStamp,
        assembler: NoAssembler,
        limits: ApiLimits::default(),
        cache: Arc::new(cache),
        hook: NoHook,
        bedrock_skip: SkipFlags::default(),
        guardrail_name: None,
        passthrough_guardrails_config: None,
    });
    UnifiedGuardrailHooks {
        registry,
        recorder: MetadataGuardrailRecorder,
        routes: Arc::new(RouteCatalog::parse(CATALOG).expect("the route catalog parses")),
        sink: Arc::new(NoSink),
        clock: Arc::new(FixedClock),
        skip_defaults: GuardrailSkipDefaults::default(),
    }
}

fn unified_base() -> Arc<GuardrailBase> {
    Arc::new(GuardrailBase {
        settings: GuardrailSettings {
            guardrail_name: Some(String::from("unmapped-probe")),
            supported_event_hooks: None,
            event_hook: None,
            default_on: false,
            mask_request_content: false,
            mask_response_content: false,
            violation_message_template: None,
            end_session_after_n_fails: None,
            on_violation: None,
            realtime_violation_message: None,
            on_sensitive_data: None,
            sensitive_data_route_to_model: None,
            sticky_session_routing: true,
            run_in_parallel: false,
            scan_raw_request: false,
            only_scan_new_messages: false,
            timeout: None,
            switches: GuardrailSwitches::default(),
        },
        mode: None,
    })
}

#[tokio::test]
async fn unlisted_pre_call_runs_the_v3_limiter() {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let (proxy_hook, endpoint_hook) = {
        let installed = harness
            .logging
            .limiter
            .get()
            .expect("the v3 limiter is installed");
        (
            Arc::clone(&installed.callbacks.proxy_hook),
            Arc::clone(&installed.callbacks.endpoint_hook),
        )
    };
    let (pre_call, execution) = guardrail_parts(Arc::new(NoUnified));
    pre_call.set_endpoint_pre_call_hook(endpoint_hook);
    install_hooks(&harness.logging, pre_call, execution);
    add_callback(&harness.logging, proxy_hook);
    let key = auth(r#"{"api_key":"key-1","rpm_limit":1,"tpm_limit":100}"#);
    let call_type = HookCallType::Unlisted("aget_responses");
    let first = data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);

    let admitted = route_hooks::pre_call_hook(
        &harness.logging,
        &key,
        Some(first.clone()),
        call_type,
        EndpointType::Generic,
    )
    .await
    .expect("the first call passes the v3 limiter");
    assert_eq!(admitted, Some(first));
    let error = route_hooks::pre_call_hook(
        &harness.logging,
        &key,
        Some(data(
            r#"{"model":"gpt-test","litellm_call_id":"call-2","max_tokens":10}"#,
        )),
        call_type,
        EndpointType::Generic,
    )
    .await
    .expect_err("the second call is over the key's rpm limit");
    let ProxyHookError::Proxy(exception) = error else {
        panic!("the rate limit rejection is a proxy exception");
    };
    assert_eq!(exception.code, "429");
    assert_eq!(exception.error_type, "rate_limit_error");
}

#[tokio::test]
async fn unlisted_call_type_reaches_pre_call_and_moderation_callbacks() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let (pre_call, execution) = guardrail_parts(Arc::new(NoUnified));
    install_hooks(&harness.logging, pre_call, execution);
    let recording = Arc::new(RecordingCallback::default());
    let callback: Arc<dyn ProxyCallback> = Arc::clone(&recording);
    add_callback(&harness.logging, callback);
    let key = auth(r#"{"api_key":"key-1"}"#);
    let call_type = HookCallType::Unlisted("aget_responses");
    let original = data(r#"{"model":"gpt-test"}"#);

    let checked = route_hooks::pre_call_hook(
        &harness.logging,
        &key,
        Some(original.clone()),
        call_type,
        EndpointType::Generic,
    )
    .await
    .expect("the pre-call hook runs for the unlisted call type");
    assert_eq!(checked, Some(original));
    let mut body = data(r#"{"model":"gpt-test"}"#);
    route_hooks::during_call_hook(&harness.logging, &mut body, &key, call_type)
        .await
        .expect("the during-call hook runs for the unlisted call type");

    assert_eq!(recording.pre_calls(), vec![call_type]);
    assert_eq!(recording.moderation(), Some(call_type));
}

#[tokio::test]
async fn unlisted_pre_call_skips_the_unified_guardrail_but_a_known_call_type_runs_it() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let probe = Arc::new(ProbeCallback::default());
    let callback: Arc<dyn ProxyCallback> = Arc::clone(&probe);
    let adapter: Arc<dyn UnifiedHooks> = Arc::new(UnifiedAdapter {
        hooks: unified_hooks(),
        callback,
        base: unified_base(),
    });
    let (pre_call, execution) = guardrail_parts(adapter);
    install_hooks(&harness.logging, pre_call, execution);
    let probe_callback: Arc<dyn ProxyCallback> = Arc::clone(&probe);
    add_callback(&harness.logging, probe_callback);
    let key = auth(r#"{"api_key":"key-1"}"#);

    let unlisted = route_hooks::pre_call_hook(
        &harness.logging,
        &key,
        Some(data(
            r#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}]}"#,
        )),
        HookCallType::Unlisted("aget_responses"),
        EndpointType::Generic,
    )
    .await
    .expect("the pre-call hook passes an unlisted call type");
    assert_eq!(
        unlisted,
        Some(data(
            r#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}]}"#
        ))
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    let listed = route_hooks::pre_call_hook(
        &harness.logging,
        &key,
        Some(data(
            r#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}]}"#,
        )),
        HookCallType::Known(CallType::Acompletion),
        EndpointType::Generic,
    )
    .await
    .expect("the pre-call hook runs a known call type");
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let content = listed
        .as_ref()
        .and_then(|body| body.get("messages"))
        .and_then(JsonValue::as_array)
        .and_then(|messages| messages.first())
        .and_then(JsonValue::as_object)
        .and_then(|message| message.get("content"))
        .and_then(JsonValue::as_str);
    assert_eq!(content, Some("[masked]"));
}

#[tokio::test]
async fn unlisted_during_call_skips_the_unified_guardrail_but_a_known_call_type_runs_it() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let probe = Arc::new(ProbeCallback::default());
    let callback: Arc<dyn ProxyCallback> = Arc::clone(&probe);
    let adapter: Arc<dyn UnifiedHooks> = Arc::new(UnifiedAdapter {
        hooks: unified_hooks(),
        callback,
        base: unified_base(),
    });
    let (pre_call, execution) = guardrail_parts(adapter);
    install_hooks(&harness.logging, pre_call, execution);
    let probe_callback: Arc<dyn ProxyCallback> = Arc::clone(&probe);
    add_callback(&harness.logging, probe_callback);
    let key = auth(r#"{"api_key":"key-1"}"#);

    let original = data(r#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}]}"#);
    let mut unlisted = original.clone();
    route_hooks::during_call_hook(
        &harness.logging,
        &mut unlisted,
        &key,
        HookCallType::Unlisted("aget_responses"),
    )
    .await
    .expect("the during-call hook passes an unlisted call type");
    assert_eq!(unlisted, original);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    let mut listed = original.clone();
    route_hooks::during_call_hook(
        &harness.logging,
        &mut listed,
        &key,
        HookCallType::Known(CallType::Acompletion),
    )
    .await
    .expect("the during-call hook runs a known call type");
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}
