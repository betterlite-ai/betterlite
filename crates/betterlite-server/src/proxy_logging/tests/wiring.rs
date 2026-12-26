use std::collections::BTreeMap;
use std::future::Future;
use std::future::ready;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_batch_guardrails::hook::{
    GuardrailsOnlyPreCall as _, PreCallInput, is_content_block, naming_guardrail,
};
use betterlite_core::api::file_batch_guardrails::record_json::text::RecordText;
use betterlite_core::api::file_batch_guardrails::record_json::{RecordJson, RecordObject};
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_core::api::messages_stream_logging::slots::{HookFailure, PostCallFailureHook as _};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use futures_util::future::BoxFuture;
use rstest::rstest;

use super::{build, default_parts, key, stub_callback};
use crate::api::proxy_endpoint_support::{
    DisconnectRelease, ParallelLimiterHook, ParallelLimiterHooks as _,
};
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{
    HttpException, ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback, ProxyCallbackSource,
};
use crate::guardrails::pre_call_hook::prompt::{PromptCompile, PromptTemplates};
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::shared::CLASS_NAME;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::adapters::{LimiterCallbackFactory, LimiterCallbacks, LimiterHookSet};
use crate::proxy_logging::ports::batch::{
    BatchHookError, GuardrailsOnlyPreCallAdapter, GuardrailsOnlyPreCallPort,
};
use crate::proxy_logging::ports::{LimiterReleasePort, LoggingPostCallFailure};
use crate::proxy_logging::state::{
    CallbackEntry, FailureCall, ProxyLoggingError, callbacks, install_semantic_filter,
    installed_semantic_filter, route_hooks,
};
use crate::proxy_logging::testing;

#[tokio::test]
async fn the_semantic_filter_slot_installs_once_and_keeps_the_first() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let logging = &harness.logging;
    assert!(installed_semantic_filter(logging).is_none());
    let slot = Arc::new(SemanticFilterSlot::default());
    install_semantic_filter(logging, Arc::clone(&slot)).unwrap();
    assert!(installed_semantic_filter(logging).is_some_and(|held| Arc::ptr_eq(held, &slot)));
    let second = install_semantic_filter(logging, Arc::new(SemanticFilterSlot::default()));
    assert!(matches!(
        second,
        Err(ProxyLoggingError::SemanticFilterAlreadyInstalled)
    ));
    assert!(installed_semantic_filter(logging).is_some_and(|held| Arc::ptr_eq(held, &slot)));
}

#[tokio::test]
async fn pre_call_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let mut data = JsonMap::new();
    data.insert("model".to_owned(), JsonValue::String("gpt-4".to_owned()));
    let answered = route_hooks::pre_call_hook(
        &harness.logging,
        &principal,
        Some(data.clone()),
        HookCallType::Known(CallType::Acompletion),
        EndpointType::Generic,
    )
    .await
    .expect("the pre-call hook answers");
    assert_eq!(answered, Some(data));
    assert_eq!(harness.hooks.calls().pre_calls, 1);
}

#[tokio::test]
async fn during_call_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let mut data = JsonMap::new();
    harness.hooks.set_during(Err(ProxyHookError::Http {
        status: 429,
        detail: "slow down".to_owned(),
    }));
    let error = route_hooks::during_call_hook(
        &harness.logging,
        &mut data,
        &principal,
        HookCallType::Known(CallType::Acompletion),
    )
    .await
    .expect_err("the answered error comes back");
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 429,
            detail: "slow down".to_owned(),
        }
    );
    assert_eq!(
        harness.hooks.calls().during,
        vec![HookCallType::Known(CallType::Acompletion)]
    );
}

#[tokio::test]
async fn post_call_success_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let mut data = JsonMap::new();
    harness
        .hooks
        .set_success(Ok(JsonValue::String("replaced".to_owned())));
    let answered = route_hooks::post_call_success_hook(
        &harness.logging,
        &mut data,
        &principal,
        JsonValue::Null,
    )
    .await
    .expect("the success hook answers");
    assert_eq!(answered, JsonValue::String("replaced".to_owned()));
    assert_eq!(harness.hooks.calls().successes, 1);
}

#[tokio::test]
async fn post_call_response_headers_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let data = JsonMap::new();
    let mut headers = BTreeMap::new();
    headers.insert("x-guardrail".to_owned(), "yes".to_owned());
    harness.hooks.set_headers(headers.clone());
    let answered = route_hooks::post_call_response_headers_hook(
        &harness.logging,
        &data,
        &principal,
        &JsonValue::Null,
        None,
    )
    .await;
    assert_eq!(answered, headers);
    assert_eq!(harness.hooks.calls().headers, 1);
}

#[tokio::test]
async fn post_call_failure_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let mut data = JsonMap::new();
    let exception = HttpException {
        status: 403,
        detail: "blocked".to_owned(),
    };
    harness.hooks.set_failure(Some(exception.clone()));
    let failure = ProxyHookError::Other("boom".to_owned());
    let answered = route_hooks::post_call_failure_hook(
        &harness.logging,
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
    assert_eq!(answered, Some(exception));
    assert_eq!(harness.hooks.calls().failures, 1);
}

#[tokio::test]
async fn update_request_status_reaches_its_writer() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    route_hooks::update_request_status(&harness.logging, "call-1", RequestStatus::Success).await;
    assert_eq!(
        harness.statuses.statuses(),
        vec![("call-1".to_owned(), RequestStatus::Success)]
    );
}

struct StubTemplates;

#[async_trait]
impl PromptTemplates for StubTemplates {
    fn resolve_prompt_spec(
        &self,
        _prompt_id: &str,
        _version: Option<i64>,
        _environment: Option<&str>,
    ) -> Option<PromptSpec> {
        None
    }

    fn prompt_callback(&self, _spec: &PromptSpec) -> Option<PromptManagementClient> {
        None
    }

    async fn compile(
        &self,
        _request: PromptCompile<'_>,
    ) -> Result<ChatCompletionPrompt, ProxyHookError> {
        Err(ProxyHookError::Other("unused".to_owned()))
    }
}

#[test]
fn set_prompt_templates_reaches_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    callbacks::set_prompt_templates(&harness.logging, Arc::new(StubTemplates));
    assert_eq!(harness.hooks.calls().prompt_template_installs, 1);
}

struct GuardrailTestPort {
    calls: Mutex<Vec<(bool, JsonMap)>>,
    mark: bool,
    failure: Option<ProxyHookError>,
    guardrails: bool,
}

impl GuardrailsOnlyPreCallPort for GuardrailTestPort {
    fn has_pre_call_guardrails(&self) -> bool {
        self.guardrails
    }

    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        mut data: JsonMap,
        _call_type: CallType,
        guardrails_only: bool,
    ) -> BoxFuture<'call, Result<JsonMap, BatchHookError>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((guardrails_only, data.clone()));
        let pending = self.failure.clone();
        let mark = self.mark;
        Box::pin(async move {
            if let Some(failure) = pending {
                return Err(BatchHookError(failure));
            }
            if mark {
                data.insert("checked".to_owned(), JsonValue::Bool(true));
            }
            Ok(data)
        })
    }
}

fn guardrail_record() -> RecordObject {
    let mut record = RecordObject::new();
    record.insert(RecordText::from("n"), RecordJson::Number("1.0".to_owned()));
    record
}

#[tokio::test]
async fn guardrails_only_port_answers_the_batch_scan() {
    let port = Arc::new(GuardrailTestPort {
        calls: Mutex::new(Vec::new()),
        mark: false,
        failure: None,
        guardrails: true,
    });
    let adapter_port = Arc::clone(&port);
    let adapter = GuardrailsOnlyPreCallAdapter { port: adapter_port };
    assert!(adapter.has_pre_call_guardrails());
    let principal = key();
    let answered = adapter
        .pre_call_hook(PreCallInput {
            user_api_key_dict: &principal,
            data: guardrail_record(),
            call_type: CallType::Acompletion,
            guardrails_only: true,
        })
        .await
        .expect("the port answers");
    assert_eq!(
        answered.get(&RecordText::from("n")),
        Some(&RecordJson::Number("1.0".to_owned()))
    );
    let recorded = port
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(recorded.len(), 1);
    let (guardrails_only, body) = recorded.first().expect("the port was asked");
    assert!(*guardrails_only);
    let parsed = "1.0".parse::<JsonValue>().expect("the literal parses");
    assert_eq!(body.get("n"), Some(&parsed));
}

#[test]
fn guardrails_only_port_reports_whether_a_guardrail_is_installed() {
    let without = GuardrailsOnlyPreCallAdapter {
        port: Arc::new(GuardrailTestPort {
            calls: Mutex::new(Vec::new()),
            mark: false,
            failure: None,
            guardrails: false,
        }),
    };
    assert!(!without.has_pre_call_guardrails());
    let installed = GuardrailsOnlyPreCallAdapter {
        port: Arc::new(GuardrailTestPort {
            calls: Mutex::new(Vec::new()),
            mark: false,
            failure: None,
            guardrails: true,
        }),
    };
    assert!(installed.has_pre_call_guardrails());
}

#[tokio::test]
async fn guardrails_only_port_returns_the_modified_record() {
    let port = Arc::new(GuardrailTestPort {
        calls: Mutex::new(Vec::new()),
        mark: true,
        failure: None,
        guardrails: true,
    });
    let adapter = GuardrailsOnlyPreCallAdapter { port };
    let principal = key();
    let answered = adapter
        .pre_call_hook(PreCallInput {
            user_api_key_dict: &principal,
            data: guardrail_record(),
            call_type: CallType::Acompletion,
            guardrails_only: false,
        })
        .await
        .expect("the port answers");
    assert_eq!(
        answered.get(&RecordText::from("checked")),
        Some(&RecordJson::Bool(true))
    );
}

// what the batch scan decides about a record the guardrail chain failed
async fn content_block_verdict(failure: ProxyHookError) -> bool {
    let adapter = GuardrailsOnlyPreCallAdapter {
        port: Arc::new(GuardrailTestPort {
            calls: Mutex::new(Vec::new()),
            mark: false,
            failure: Some(failure),
            guardrails: true,
        }),
    };
    let principal = key();
    let raised = adapter
        .pre_call_hook(PreCallInput {
            user_api_key_dict: &principal,
            data: guardrail_record(),
            call_type: CallType::Acompletion,
            guardrails_only: true,
        })
        .await
        .expect_err("the port fails the record");
    is_content_block(&raised)
}

#[derive(Clone, Copy)]
enum BatchFailure {
    SensitiveDataRoute,
    ModifyResponse,
    ProxyException,
    RejectedRequest,
    Other,
}

fn batch_failure(kind: BatchFailure) -> ProxyHookError {
    match kind {
        BatchFailure::SensitiveDataRoute => {
            ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
                session_id: "session".to_owned(),
                route_to_model: "on-prem".to_owned(),
                guardrail_name: Some("routing".to_owned()),
                sticky_session_routing: false,
                detection_info: BTreeMap::new(),
            }))
        }
        BatchFailure::ModifyResponse => {
            ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
                message: "rewritten".to_owned(),
                model: "gpt-4".to_owned(),
                guardrail_name: Some("rewriter".to_owned()),
                detection_info: BTreeMap::new(),
                original_response: None,
            }))
        }
        BatchFailure::ProxyException => ProxyHookError::Proxy(Box::new(ProxyException {
            message: "upstream failed".to_owned(),
            error_type: "APIError".to_owned(),
            param: None,
            code: "500".to_owned(),
            openai_code: Some("500".to_owned()),
            headers: BTreeMap::new(),
            provider_specific_fields: BTreeMap::new(),
        })),
        BatchFailure::RejectedRequest => ProxyHookError::RejectedRequest {
            message: "rejected".to_owned(),
            model: "gpt-4".to_owned(),
        },
        BatchFailure::Other => ProxyHookError::Other("boom".to_owned()),
    }
}

// LiteLLM's _is_content_block: a failure carrying a block status is an intentional block
#[rstest]
#[case::bad_request(400_u16, true)]
#[case::forbidden(403_u16, true)]
#[case::unprocessable(422_u16, true)]
#[case::unauthorized(401_u16, false)]
#[case::timeout(408_u16, false)]
#[case::rate_limited(429_u16, false)]
#[case::server_error(500_u16, false)]
#[tokio::test]
async fn batch_port_block_statuses_are_content_blocks(#[case] status: u16, #[case] expected: bool) {
    let failure = ProxyHookError::Http {
        status,
        detail: "blocked".to_owned(),
    };
    assert_eq!(
        content_block_verdict(failure).await,
        expected,
        "status {status}"
    );
}

#[rstest]
#[case::sensitive_data_route(BatchFailure::SensitiveDataRoute)]
#[case::modify_response(BatchFailure::ModifyResponse)]
#[tokio::test]
async fn batch_port_flow_changing_failures_are_content_blocks(#[case] kind: BatchFailure) {
    assert!(content_block_verdict(batch_failure(kind)).await);
}

#[rstest]
#[case::proxy_exception(BatchFailure::ProxyException)]
#[case::rejected_request(BatchFailure::RejectedRequest)]
#[case::other(BatchFailure::Other)]
#[tokio::test]
async fn batch_port_technical_failures_are_not_content_blocks(#[case] kind: BatchFailure) {
    assert!(!content_block_verdict(batch_failure(kind)).await);
}

// LiteLLM's _is_content_block: a GuardrailRaisedException answers its own blocked_content
#[rstest]
#[case::blocked(true, true)]
#[case::not_blocked(false, false)]
#[tokio::test]
async fn batch_port_raised_guardrail_keeps_its_blocked_content(
    #[case] blocked_content: bool,
    #[case] expected: bool,
) {
    let failure = ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: Some("content".to_owned()),
        status: 400,
        blocked_content,
    };
    assert_eq!(content_block_verdict(failure).await, expected);
}

// LiteLLM's _naming_guardrail: the name the failure recorded, at the top or in a dict detail
#[test]
fn batch_port_names_the_guardrail_that_raised() {
    let raised = ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: Some("content".to_owned()),
        status: 400,
        blocked_content: true,
    };
    assert_eq!(
        naming_guardrail(&BatchHookError(raised)),
        Some("content".to_owned())
    );
    assert_eq!(
        naming_guardrail(&BatchHookError(batch_failure(
            BatchFailure::SensitiveDataRoute
        ))),
        Some("routing".to_owned())
    );
    assert_eq!(
        naming_guardrail(&BatchHookError(batch_failure(BatchFailure::ModifyResponse))),
        Some("rewriter".to_owned())
    );
    let unnamed = ProxyHookError::Http {
        status: 403,
        detail: "blocked".to_owned(),
    };
    assert_eq!(naming_guardrail(&BatchHookError(unnamed)), None);
}

#[tokio::test]
async fn stream_failure_port_reports_the_proxy_answer() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let hook = LoggingPostCallFailure::new(Arc::clone(&harness.logging), key(), JsonMap::new());
    let failure = ReportedFailure {
        kind: "APIError".to_owned(),
        message: "upstream died".to_owned(),
    };
    hook.post_call_failure(&failure)
        .await
        .expect("no exception means no HTTP failure");
    let exception = HttpException {
        status: 400,
        detail: "blocked".to_owned(),
    };
    harness.hooks.set_failure(Some(exception));
    let answered = hook
        .post_call_failure(&failure)
        .await
        .expect_err("an exception maps to HookFailure::Http");
    assert_eq!(answered, HookFailure::Http);
    assert_eq!(harness.hooks.calls().failures, 2);
}

struct ReleaseHandler;

#[derive(Debug, thiserror::Error)]
#[error("the release failed")]
struct ReleaseError;

impl DisconnectRelease for ReleaseHandler {
    type Failure = ReleaseError;

    fn release_on_disconnect(
        &self,
        _principal: &UserAPIKeyAuth,
        _call_id: Option<&str>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send {
        ready(Ok(()))
    }
}

#[test]
fn disconnect_release_port_selects_the_v3_limiter() {
    let v3 = LimiterReleasePort::v3(ReleaseHandler);
    assert!(matches!(
        v3.parallel_request_limiter(),
        Some(ParallelLimiterHook::V3(_))
    ));
    let older = LimiterReleasePort::<ReleaseHandler>::older();
    assert!(older.parallel_request_limiter().is_none());
}

struct RecordingLimiterFactory {
    factory: V3LimiterCallbacks,
    seen: Mutex<Vec<(Arc<RateLimitPreCallHook>, Arc<RequestStashes>)>>,
}

impl LimiterCallbackFactory<RateLimitPreCallHook> for RecordingLimiterFactory {
    fn build(
        &self,
        limiter: &Arc<RateLimitPreCallHook>,
        stashes: &Arc<RequestStashes>,
    ) -> LimiterCallbacks {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((Arc::clone(limiter), Arc::clone(stashes)));
        self.factory.build(limiter, stashes)
    }
}

#[test]
fn limiter_callbacks_share_one_instance_and_request_stash() {
    let fake = fake_limiter();
    let factory = RecordingLimiterFactory {
        factory: V3LimiterCallbacks {
            batch_store: fake.batch_store,
            window_size: 60,
        },
        seen: Mutex::new(Vec::new()),
    };
    let limiter = fake.hook;
    let stashes = Arc::new(RequestStashes::default());
    let set = LimiterHookSet::assemble(&factory, Arc::clone(&limiter), Arc::clone(&stashes));
    assert!(Arc::ptr_eq(&set.limiter, &limiter));
    assert!(Arc::ptr_eq(&set.stashes, &stashes));
    let shared = &set.callbacks.release.shared;
    assert!(Arc::ptr_eq(&shared.limiter, &limiter));
    assert!(Arc::ptr_eq(&shared.stashes, &stashes));
    assert_eq!(set.callbacks.success.callback_name(), CLASS_NAME);
    assert_eq!(set.callbacks.failure.callback_name(), CLASS_NAME);
    assert_eq!(set.callbacks.proxy_hook.class_name(), CLASS_NAME);
    let seen = factory
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(seen.len(), 1);
    let (recorded_limiter, recorded_stashes) = seen.first().expect("the factory was asked");
    assert!(Arc::ptr_eq(recorded_limiter, &limiter));
    assert!(Arc::ptr_eq(recorded_stashes, &stashes));
}

struct ToggleSource {
    enabled: AtomicBool,
}

impl ProxyCallbackSource for ToggleSource {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let enabled = self.enabled.load(Ordering::SeqCst);
        Box::pin(async move {
            if enabled {
                vec![stub_callback("dynamic")]
            } else {
                Vec::new()
            }
        })
    }
}

#[tokio::test]
async fn callback_sources_are_asked_on_every_listing() {
    let logging = build(default_parts());
    let source = Arc::new(ToggleSource {
        enabled: AtomicBool::new(false),
    });
    let registered_source = Arc::clone(&source);
    callbacks::add_proxy_callbacks(&logging, registered_source);
    assert!(callbacks::callbacks(&logging).await.is_empty());
    source.enabled.store(true, Ordering::SeqCst);
    let listed = callbacks::callbacks(&logging).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed.first().map(|callback| callback.class_name()),
        Some("dynamic")
    );
}

struct GuardProbe;

#[async_trait]
impl ProxyCallback for GuardProbe {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks
    }

    fn class_name(&self) -> &'static str {
        "guard"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        true
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        true
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        _principal: &UserAPIKeyAuth,
        _data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        Ok(PreCallReturn::Text("checked".to_owned()))
    }
}

struct GuardSource(Mutex<Vec<Arc<dyn ProxyCallback>>>);

impl ProxyCallbackSource for GuardSource {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(ready(self.0.lock().unwrap().clone()))
    }
}

#[tokio::test]
async fn guardrail_source_keeps_hooks() {
    let logging = build(default_parts());
    logging
        .callbacks
        .write()
        .unwrap()
        .push(CallbackEntry::Built(stub_callback("built")));
    callbacks::add_proxy_callbacks(
        &logging,
        Arc::new(ToggleSource {
            enabled: AtomicBool::new(true),
        }),
    );
    let guard: Arc<dyn ProxyCallback> = Arc::new(GuardProbe);
    let source = Arc::new(GuardSource(Mutex::new(vec![Arc::clone(&guard)])));
    callbacks::add_guardrail_callbacks(&logging, Arc::<GuardSource>::clone(&source));
    let listed = callbacks::callbacks(&logging).await;
    assert_eq!(
        listed
            .iter()
            .map(|item| item.class_name())
            .collect::<Vec<_>>(),
        ["built", "guard", "dynamic"]
    );
    let callback = &listed[1];
    assert!(Arc::ptr_eq(callback, &guard));
    assert!(callback.overrides().request.pre_call);
    assert_eq!(
        callback
            .pre_call(
                &key(),
                &mut JsonMap::new(),
                HookCallType::Known(CallType::Acompletion)
            )
            .await
            .unwrap(),
        PreCallReturn::Text("checked".to_owned())
    );
    source.0.lock().unwrap().clear();
    assert_eq!(callbacks::callbacks(&logging).await.len(), 2);
}
