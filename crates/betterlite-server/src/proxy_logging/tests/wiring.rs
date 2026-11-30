use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_batch_guardrails::hook::{
    GuardrailsOnlyPreCall as _, PreCallInput, is_content_block,
};
use betterlite_core::api::file_batch_guardrails::record_json::text::RecordText;
use betterlite_core::api::file_batch_guardrails::record_json::{RecordJson, RecordObject};
use betterlite_core::api::messages_stream_logging::seams::ReportedFailure;
use betterlite_core::api::messages_stream_logging::slots::{HookFailure, PostCallFailureHook as _};
use betterlite_core::routes::CallType;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use futures_util::future::BoxFuture;

use super::{build, default_parts, fake_logger, key, stub_callback};
use crate::api::proxy_endpoint_support::{
    DisconnectRelease, ParallelLimiterHook, ParallelLimiterHooks as _,
};
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{
    HttpException, ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::prompt::{PromptCompile, PromptTemplates};
use crate::passthrough::EndpointType;
use crate::proxy_logging::adapters::{LimiterCallbackFactory, LimiterCallbacks, LimiterHookSet};
use crate::proxy_logging::ports::batch::{GuardrailsOnlyPreCallAdapter, GuardrailsOnlyPreCallPort};
use crate::proxy_logging::ports::{LimiterReleasePort, LoggingPostCallFailure};
use crate::proxy_logging::state::{FailureCall, ProxyCallbackSource};
use crate::proxy_logging::testing;

#[tokio::test]
async fn pre_call_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let mut data = JsonMap::new();
    data.insert("model".to_owned(), JsonValue::String("gpt-4".to_owned()));
    let answered = harness
        .logging
        .pre_call_hook(
            &principal,
            Some(data.clone()),
            CallType::Acompletion,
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
    let error = harness
        .logging
        .during_call_hook(&mut data, &principal, CallType::Acompletion)
        .await
        .expect_err("the answered error comes back");
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 429,
            detail: "slow down".to_owned(),
        }
    );
    assert_eq!(harness.hooks.calls().during, vec![CallType::Acompletion]);
}

#[tokio::test]
async fn post_call_success_hook_forwards_to_the_installed_service() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let principal = key();
    let mut data = JsonMap::new();
    harness
        .hooks
        .set_success(Ok(JsonValue::String("replaced".to_owned())));
    let answered = harness
        .logging
        .post_call_success_hook(&mut data, &principal, JsonValue::Null)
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
    let answered = harness
        .logging
        .post_call_response_headers_hook(&data, &principal, &JsonValue::Null, None)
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
    let answered = harness
        .logging
        .post_call_failure_hook(FailureCall {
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
        })
        .await;
    assert_eq!(answered, Some(exception));
    assert_eq!(harness.hooks.calls().failures, 1);
}

#[tokio::test]
async fn update_request_status_reaches_its_writer() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    harness
        .logging
        .update_request_status("call-1", RequestStatus::Success)
        .await;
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
    harness
        .logging
        .set_prompt_templates(Arc::new(StubTemplates));
    assert_eq!(harness.hooks.calls().prompt_template_installs, 1);
}

struct GuardrailTestPort {
    calls: Mutex<Vec<bool>>,
    mark: bool,
}

impl GuardrailsOnlyPreCallPort for GuardrailTestPort {
    fn has_pre_call_guardrails(&self) -> bool {
        true
    }

    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        mut data: JsonMap,
        _call_type: CallType,
        guardrails_only: bool,
    ) -> BoxFuture<'call, Result<JsonMap, ProxyHookError>> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.push(guardrails_only);
        let mark = self.mark;
        Box::pin(async move {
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
    });
    let adapter = GuardrailsOnlyPreCallAdapter { port: port.clone() };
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
    assert_eq!(
        port.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        vec![true]
    );
}

#[tokio::test]
async fn guardrails_only_port_returns_the_modified_record() {
    let port = Arc::new(GuardrailTestPort {
        calls: Mutex::new(Vec::new()),
        mark: true,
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

struct FailingGuardrailPort {
    failure: ProxyHookError,
}

impl GuardrailsOnlyPreCallPort for FailingGuardrailPort {
    fn has_pre_call_guardrails(&self) -> bool {
        true
    }

    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        _data: JsonMap,
        _call_type: CallType,
        _guardrails_only: bool,
    ) -> BoxFuture<'call, Result<JsonMap, ProxyHookError>> {
        let failure = self.failure.clone();
        Box::pin(async move { Err(failure) })
    }
}

// LiteLLM's _is_content_block: GuardrailsOnlyPreCallAdapter's failure is judged by its status
#[tokio::test]
async fn batch_port_block_statuses_are_content_blocks() {
    for status in [
        400_u16, 403_u16, 422_u16, 401_u16, 408_u16, 429_u16, 500_u16,
    ] {
        let adapter = GuardrailsOnlyPreCallAdapter {
            port: Arc::new(FailingGuardrailPort {
                failure: ProxyHookError::Http {
                    status,
                    detail: "blocked".to_owned(),
                },
            }),
        };
        assert!(adapter.has_pre_call_guardrails());
        let principal = key();
        let failure = adapter
            .pre_call_hook(PreCallInput {
                user_api_key_dict: &principal,
                data: guardrail_record(),
                call_type: CallType::Acompletion,
                guardrails_only: true,
            })
            .await
            .expect_err("the port fails the record");
        assert_eq!(
            is_content_block(&failure),
            matches!(status, 400 | 403 | 422),
            "status {status}"
        );
    }
}

#[tokio::test]
async fn batch_port_flow_changing_failures_are_content_blocks() {
    let failures = [
        ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
            session_id: "session".to_owned(),
            route_to_model: "on-prem".to_owned(),
            guardrail_name: Some("routing".to_owned()),
            sticky_session_routing: false,
            detection_info: BTreeMap::new(),
        })),
        ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
            message: "rewritten".to_owned(),
            model: "gpt-4".to_owned(),
            guardrail_name: Some("rewriter".to_owned()),
            detection_info: BTreeMap::new(),
            original_response: None,
        })),
    ];
    for failure in failures {
        let adapter = GuardrailsOnlyPreCallAdapter {
            port: Arc::new(FailingGuardrailPort { failure }),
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
        assert!(is_content_block(&raised));
    }
}

// LiteLLM's _is_content_block: a GuardrailRaisedException answers its own blocked_content
#[tokio::test]
async fn batch_port_raised_guardrail_keeps_its_blocked_content() {
    for (blocked, expected) in [(true, true), (false, false)] {
        let adapter = GuardrailsOnlyPreCallAdapter {
            port: Arc::new(FailingGuardrailPort {
                failure: ProxyHookError::GuardrailRaised {
                    message: "blocked".to_owned(),
                    guardrail_name: Some("content".to_owned()),
                    status: 400,
                    blocked_content: blocked,
                },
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
        assert_eq!(is_content_block(&raised), expected);
    }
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
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send {
        async { Ok(()) }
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

struct FakeLimiter;

struct RecordingLimiterFactory {
    seen: Mutex<Vec<(Arc<FakeLimiter>, Arc<RequestStashSlot>)>>,
}

impl RecordingLimiterFactory {
    fn record(&self, limiter: &Arc<FakeLimiter>, stash: &Arc<RequestStashSlot>) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push((Arc::clone(limiter), Arc::clone(stash)));
    }
}

impl LimiterCallbackFactory<FakeLimiter> for RecordingLimiterFactory {
    fn build(&self, limiter: &Arc<FakeLimiter>, stash: &Arc<RequestStashSlot>) -> LimiterCallbacks {
        self.record(limiter, stash);
        LimiterCallbacks {
            success: fake_logger("limiter_success"),
            failure: fake_logger("limiter_failure"),
            proxy_hook: stub_callback("limiter_hook"),
        }
    }
}

#[test]
fn limiter_callbacks_share_one_instance_and_request_stash() {
    let factory = RecordingLimiterFactory {
        seen: Mutex::new(Vec::new()),
    };
    let limiter = Arc::new(FakeLimiter);
    let stash = Arc::new(RequestStashSlot::default());
    let set = LimiterHookSet::assemble(&factory, Arc::clone(&limiter), Arc::clone(&stash));
    assert!(Arc::ptr_eq(&set.limiter, &limiter));
    assert!(Arc::ptr_eq(&set.stash, &stash));
    assert_eq!(set.callbacks.success.callback_name(), "limiter_success");
    assert_eq!(set.callbacks.failure.callback_name(), "limiter_failure");
    assert_eq!(set.callbacks.proxy_hook.class_name(), "limiter_hook");
    let seen = factory
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(seen.len(), 1);
    let (recorded_limiter, recorded_stash) = seen.first().expect("the factory was asked");
    assert!(Arc::ptr_eq(recorded_limiter, &limiter));
    assert!(Arc::ptr_eq(recorded_stash, &stash));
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
    logging.add_proxy_callbacks(source.clone());
    assert!(logging.callbacks().await.is_empty());
    source.enabled.store(true, Ordering::SeqCst);
    let listed = logging.callbacks().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed.first().map(|callback| callback.class_name()),
        Some("dynamic")
    );
}
