mod headers;
mod queued;
mod served;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_read_routes::polling::PollingRouteStore;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::callback_logger::hook_call::LoggingHookCall;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::{BoxFuture, Either, select};
use indexmap::IndexMap;
use rstest::rstest;
use scopeguard::guard;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::timeout;

use self::served::{SEEDED_START, seeded_rig};
use super::harness::{
    Answer, FakeProcessor, FakeReply, MODEL_BODY, MemoryCache, config, managed_response_id,
    master_config, memory_store, no_cache_store, provider_request, read_state, record_for,
    router_for, send,
};
use crate::alerting::bindings::install as install_alert_bindings;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::responses_read_routes::processor::{
    ProviderOperation, ProviderOutcome, ResponsesProcessor,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::handler_hooks::tests::{PausedFailure, SlowLogger, WritingHooks};
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::inference::success_logging::tests::scripted::ScriptedHooks;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::lift::NO_UPSTREAM_LLM_CALL_KEY;
use crate::failure_hook::ports::{FailureLogging as _, RequestStatus};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::ports::{
    DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall as HookSuccessCall,
};
use crate::proxy_logging::state::CallbackEntry;
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter, TestProxyLogging};
use crate::proxy_logging::translations::registry::{install_translations, translation_registry};
use crate::routes::chat::call_hooks::tests::{drain_tasks, json};
use crate::routes::tests::state_for;
use crate::state::ServerState;

// the hook's replacement names no model, which the route still answers as the client's alias
const HOOKED_GET: &str = r#"{"id":"resp_hooked","model":null,"object":"response","created_at":1,"status":"completed","output":[]}"#;

// the read routes over a fake provider, with the recording hooks on the server's own ProxyLogging
struct Rig {
    server: Arc<ServerState>,
    router: Router,
    test: TestProxyLogging,
    fake: Arc<FakeProcessor>,
}

fn rig(reply: FakeReply, polling: Arc<dyn PollingRouteStore>) -> Rig {
    let fake = FakeProcessor::new(reply);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
    rig_over(state_for(&master_config()), processor, fake, polling)
}

fn rig_over(
    server: Arc<ServerState>,
    processor: Arc<dyn ResponsesProcessor>,
    fake: Arc<FakeProcessor>,
    polling: Arc<dyn PollingRouteStore>,
) -> Rig {
    let logging = Arc::clone(&server.shared.proxy_logging);
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(&logging, Arc::<RecordingProxyHooks>::clone(&hooks));
    let statuses = Arc::new(RecordingStatusWriter::default());
    install_request_status_writer(&logging, Arc::<RecordingStatusWriter>::clone(&statuses));
    let (state, _recorder) = read_state(&server, ModelDefaults::default(), processor, polling);
    Rig {
        router: router_for(state),
        server,
        test: TestProxyLogging {
            logging,
            hooks,
            statuses,
        },
        fake,
    }
}

// a routed call's leftovers on the fake's answer, or an immediate routing failure
struct Routed {
    inner: Arc<FakeProcessor>,
    failure: Option<LlmApiFailure>,
    hidden: JsonMap,
}

#[async_trait]
impl ResponsesProcessor for Routed {
    async fn invoke(
        &self,
        operation: ProviderOperation,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<ProviderOutcome, LlmApiFailure> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        let name = Json::Text(String::from("openai/gpt-4o-mini"));
        let deployment = IndexMap::from([(String::from("deployment"), name)]);
        let metadata = (String::from("litellm_metadata"), Json::Object(deployment));
        logging.lock().unwrap().litellm_params.extend([metadata]);
        let mut outcome = self.inner.invoke(operation, data, auth, logging).await?;
        outcome.hidden.clone_from(&self.hidden);
        Ok(outcome)
    }
}

fn routed_rig(reply: FakeReply, failure: Option<LlmApiFailure>) -> Rig {
    let fake = FakeProcessor::new(reply);
    let routed = Routed {
        inner: Arc::clone(&fake),
        failure,
        hidden: serde_json::from_str(r#"{"model_id": "dep-read"}"#).unwrap(),
    };
    rig_over(
        state_for(&master_config()),
        Arc::new(routed),
        fake,
        no_cache_store(),
    )
}

fn not_found() -> LlmApiFailure {
    LlmApiFailure::from((404_u16, JsonValue::String(String::from("no such response"))))
}

fn install_writing(rig: &Rig, metadata: &str) {
    let writing = WritingHooks {
        wait_for_log: None,
        inner: Arc::clone(&rig.test.hooks),
        metadata: serde_json::from_str(metadata).unwrap(),
    };
    install_hooks_service(&rig.test.logging, Arc::new(writing));
}

fn install_slow_during(rig: &Rig) {
    rig.test.hooks.set_during(Err(refusal()));
    let slow = ScriptedHooks {
        inner: Arc::clone(&rig.test.hooks),
        during_delay: Duration::from_millis(300),
        guardrail_entry: None,
    };
    install_hooks_service(&rig.test.logging, Arc::new(slow));
}

async fn read(rig: &Rig, method: Method, path: &str) -> Answer {
    let request = provider_request(method, path, MODEL_BODY, &master_caller(), "read-call");
    send(&rig.router, request).await
}

async fn get(rig: &Rig) -> Answer {
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    read(rig, Method::GET, &format!("/v1/responses/{managed}")).await
}

pub(super) fn refusal() -> ProxyHookError {
    ProxyHookError::Http {
        status: 403,
        detail: String::from("the read hook refused"),
    }
}

#[tokio::test]
async fn read_hooks_get_answers_the_hooked_body_with_the_route_encryption() {
    let rig = rig(FakeReply::Get, no_cache_store());
    rig.test
        .hooks
        .set_success(Ok(serde_json::from_str(HOOKED_GET).unwrap()));
    let header = (String::from("x-read-hook"), String::from("set"));
    rig.test.hooks.set_headers(BTreeMap::from([header]));
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("x-read-hook").as_deref(), Some("set"));
    assert_eq!(answer.json()["model"], "mock-model");
    let returned = answer.json()["id"].as_str().unwrap().to_owned();
    // the hook's id went out encrypted, so the route encrypted the hooked body and not the provider's
    assert_ne!(returned, "resp_hooked");
    let mut decision = IndexMap::from([(String::from("response_id"), Json::Text(returned))]);
    let principal = master_caller().principal;
    let policy = &ResponsesReadState::from_server(&rig.server).policy;
    policy
        .authorize(ResponsesCall::Get, &mut decision, &principal)
        .unwrap();
    assert_eq!(
        decision["response_id"],
        Json::Text(String::from("resp_hooked"))
    );
    drain_tasks(&rig.server).await;
    let calls = rig.test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Unlisted("aget_responses")]);
    assert_eq!((calls.successes, calls.headers, calls.failures), (1, 1, 0));
    let statuses = rig.test.statuses.statuses();
    assert_eq!(
        statuses,
        [(String::from("read-call"), RequestStatus::Success)]
    );
}

#[rstest]
#[case::delete(FakeReply::Delete, Method::DELETE, "", "adelete_responses")]
#[case::cancel(FakeReply::Cancel, Method::POST, "/cancel", "acancel_responses")]
#[tokio::test]
async fn read_hooks_mutations_run_the_during_hook_with_their_route_type(
    #[case] reply: FakeReply,
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] route_type: &'static str,
) {
    let rig = rig(reply, no_cache_store());
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    let answer = read(&rig, method, &format!("/v1/responses/{managed}{suffix}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    let calls = rig.test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Unlisted(route_type)]);
    assert_eq!(calls.successes, 1);
}

#[tokio::test]
async fn read_hooks_input_items_run_the_during_hook_as_alist_input_items() {
    let rig = rig(FakeReply::Items, no_cache_store());
    let path = "/v1/responses/resp_items/input_items";
    let answer = read(&rig, Method::GET, path).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["object"], "list");
    assert!(answer.json().get("_hidden_params").is_none());
    let calls = rig.test.hooks.calls();
    assert_eq!(
        calls.during,
        [HookCallType::Known(CallType::AlistInputItems)]
    );
    assert_eq!(calls.successes, 1);
}

#[tokio::test]
async fn read_hooks_input_items_during_failure_answers_its_error() {
    let rig = rig(FakeReply::Items, no_cache_store());
    rig.test.hooks.set_during(Err(refusal()));
    let answer = read(&rig, Method::GET, "/v1/responses/resp_items/input_items").await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let body = answer.json().to_string();
    assert!(body.contains("the read hook refused"), "{body}");
    drain_tasks(&rig.server).await;
    let calls = rig.test.hooks.calls();
    // the error handler runs the headers hook over no response
    assert_eq!((calls.successes, calls.headers, calls.failures), (0, 1, 1));
    assert!(rig.test.statuses.statuses().is_empty());
}

#[rstest]
#[case::during_call(true)]
#[case::post_call(false)]
#[tokio::test]
async fn read_hooks_refusals_answer_the_failure_hooks_replacement_once(#[case] during: bool) {
    let rig = seeded_rig();
    if during {
        rig.test.hooks.set_during(Err(refusal()));
    } else {
        rig.test.hooks.set_success(Err(refusal()));
    }
    rig.test.hooks.set_failure(Some(HttpException {
        status: 422,
        detail: String::from("replaced by the failure hook"),
    }));
    let header = (String::from("x-read-failure"), String::from("set"));
    rig.test.hooks.set_headers(BTreeMap::from([header]));
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body = answer.json().to_string();
    assert!(body.contains("replaced by the failure hook"), "{body}");
    assert_eq!(answer.header("x-read-failure").as_deref(), Some("set"));
    drain_tasks(&rig.server).await;
    assert_eq!(rig.test.hooks.calls().failures, 1);
    // the failure hook got the read's own logging object, with the pre-call step's start time on it
    let handed = rig.test.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let started = JsonValue::String(String::from(SEEDED_START));
    assert_eq!(handed[0].details().start_time, Some(started));
}

#[rstest]
#[case::hook_refuses_first(false, StatusCode::FORBIDDEN)]
#[case::provider_fails_first(true, StatusCode::NOT_FOUND)]
#[tokio::test]
async fn read_hooks_a_failed_call_beside_a_refusal_runs_the_failure_hook_once(
    #[case] slow_hook: bool,
    #[case] status: StatusCode,
) {
    let rig = routed_rig(FakeReply::Get, Some(not_found()));
    if slow_hook {
        install_slow_during(&rig);
    } else {
        rig.test.hooks.set_during(Err(refusal()));
    }
    let answer = get(&rig).await;
    assert_eq!(answer.status, status);
    drain_tasks(&rig.server).await;
    assert_eq!(rig.test.hooks.calls().failures, 1);
}

#[tokio::test]
async fn read_hooks_provider_answer_is_logged_despite_a_late_during_refusal() {
    let rig = rig(FakeReply::Get, no_cache_store());
    install_slow_during(&rig);
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&rig.server, &seen);
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    drain_tasks(&rig.server).await;
    // wrapper_async logs the provider's answer it got before the gather raised the refusal
    assert_eq!(seen.logged().len(), 1);
}

// a refusal answers its error before the provider's answer logs, so neither answer waits on the success callbacks
#[rstest]
#[case::served(false, StatusCode::OK)]
#[case::refused(true, StatusCode::FORBIDDEN)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_hooks_get_answers_while_a_slow_success_logger_runs(
    #[case] refuses: bool,
    #[case] status: StatusCode,
) {
    let rig = routed_rig(FakeReply::Get, None);
    if refuses {
        rig.test.hooks.set_success(Err(refusal()));
    }
    let slow = Arc::new(SlowLogger::default());
    record_successes(&rig.server, &slow);
    let answer = get(&rig).await;
    assert_eq!(answer.status, status);
    if !refuses {
        assert_eq!(
            answer.header("x-litellm-model-name").as_deref(),
            Some("openai/gpt-4o-mini")
        );
    }
    assert!(slow.seen.logged().is_empty());
    slow.release.notify_one();
    drain_tasks(&rig.server).await;
    assert_eq!(slow.seen.logged().len(), 1);
}

// a logger that reads the call details, as LiteLLM's CustomLogger gets kwargs and the response object; a failure event records None
#[derive(Default)]
pub(super) struct CallDetailsLogger {
    pub(super) calls: Mutex<Vec<Option<Arc<SuccessCall>>>>,
}

#[async_trait]
impl CallbackLogger for CallDetailsLogger {
    fn callback_name(&self) -> &'static str {
        "call_details_logger"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        _event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.calls.lock().unwrap().push(Some(call));
        Ok(())
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.calls.lock().unwrap().push(None);
        Ok(())
    }
}

#[tokio::test]
async fn read_hooks_delete_hands_callbacks_its_result_without_a_standard_payload() {
    let rig = rig(FakeReply::Delete, no_cache_store());
    let seen = Arc::new(CallDetailsLogger::default());
    record_successes(&rig.server, &seen);
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    let answer = read(&rig, Method::DELETE, &format!("/v1/responses/{managed}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["deleted"], true);
    drain_tasks(&rig.server).await;
    assert_eq!(seen.calls.lock().unwrap().len(), 1);
    let _call = logged_delete(&seen);
}

fn logged_delete(logger: &CallDetailsLogger) -> Arc<SuccessCall> {
    let calls = logger.calls.lock().unwrap();
    let mut successes = calls.iter().flatten();
    let call = successes.next().unwrap();
    assert!(successes.next().is_none());
    let Json::Object(result) = &call.response else {
        panic!("the delete result is an object: {:?}", call.response);
    };
    assert_eq!(result.get("deleted"), Some(&Json::Bool(true)));
    assert!(!call.call_details.contains_key("standard_logging_object"));
    Arc::clone(call)
}

// parallel_limiter::install, then the limiter's loggers fill_registry appends; answers the proxy hook init_callbacks registers first
pub(super) fn install_v3_limiter(server: &ServerState) -> Arc<dyn ProxyCallback> {
    let fake = fake_limiter();
    let factory = V3LimiterCallbacks {
        batch_store: fake.batch_store,
        window_size: 60,
    };
    let stashes = Arc::new(RequestStashes::default());
    let set = LimiterHookSet::assemble(&factory, fake.hook, stashes);
    let proxy_hook = Arc::clone(&set.callbacks.proxy_hook);
    let logging = &server.shared.proxy_logging;
    logging.install_limiter(set).unwrap();
    let mut registry = server.shared.callbacks.write().unwrap();
    logging.register_limiter_loggers(&mut registry);
    drop(registry);
    proxy_hook
}

// application()'s order: the limiter, its proxy hook and the extra callbacks as init_callbacks lists them, the alert bindings, the translations, then the hooks service; a case puts `first` ahead of the limiter's hook
pub(super) async fn production_hooks(
    server: &Arc<ServerState>,
    first: Vec<CallbackEntry>,
    extra: Vec<CallbackEntry>,
) {
    let limiter_hook = CallbackEntry::Built(install_v3_limiter(server));
    let logging = &server.shared.proxy_logging;
    let mut callbacks = logging.callbacks.write().unwrap();
    callbacks.extend(first);
    callbacks.push(limiter_hook);
    callbacks.extend(extra);
    drop(callbacks);
    install_alert_bindings(server).unwrap();
    install_translations(logging, translation_registry(server).unwrap()).unwrap();
    install_hooks(server).await.unwrap();
}

async fn delete_on(server: &Arc<ServerState>) -> Answer {
    let processor: Arc<dyn ResponsesProcessor> = FakeProcessor::new(FakeReply::Delete);
    let polling = no_cache_store();
    let (state, _recorder) = read_state(server, ModelDefaults::default(), processor, polling);
    let caller = master_caller();
    let managed = managed_response_id(server, &caller.principal, "resp_ok");
    let path = format!("/v1/responses/{managed}");
    // The standalone pre-call step leaves the URL absent, which skips the production proxy-only failure handlers.
    let body = format!(r#"{{"model":"mock-model","proxy_server_request":{{"url":"{path}"}}}}"#);
    let request = provider_request(Method::DELETE, &path, &body, &caller, "read-call");
    send(&router_for(state), request).await
}

pub(super) fn register_logger<Recorder>(server: &ServerState, logger: &Arc<Recorder>)
where
    Recorder: CallbackLogger + 'static,
{
    let identity = CallbackIdentity {
        class_name: logger.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let sink: Arc<dyn CallbackLogger> = Arc::<Recorder>::clone(logger);
    let mut registry = server.shared.callbacks.write().unwrap();
    let registration = registry.register(
        identity,
        CallbackSink::Logger(sink),
        CallbackList::Callbacks,
    );
    drop(registry);
    assert_eq!(registration, Registration::Registered);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_hooks_cancellation_frees_the_stash_while_failure_logging_holds_the_state() {
    let server = state_for(&master_config());
    let logger = Arc::new(PausedFailure::default());
    register_logger(&server, &logger);
    // the refusal ends the post-call chain before the limiter's hook, and the paused failure log holds its failure hook, so only the drop frees that half
    let refusing: Arc<dyn ProxyCallback> = Arc::new(RefusingCallback);
    production_hooks(&server, vec![CallbackEntry::Built(refusing)], Vec::new()).await;
    let logging = &server.shared.proxy_logging;
    let limiter = logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("read-call"));
    let _dynamic = logging.dynamic_stashes.claim(Some("read-call"));
    let owned = Arc::clone(&server);
    let request = server
        .shared
        .http
        .tracker
        .spawn(async move { delete_on(&owned).await });
    let release = guard(&logger.release, Notify::notify_one);
    let limit = Duration::from_secs(10);
    timeout(limit, logger.entered.notified()).await.unwrap();
    assert!(!limiter.stashes.is_empty());
    request.abort();
    timeout(limit, async {
        assert!(matches!(request.await, Err(error) if error.is_cancelled()));
        logger.success.notified().await;
        while !logging.dynamic_stashes.is_empty() || !limiter.stashes.is_empty() {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(release);
    drain_tasks(&server).await;
}

#[tokio::test]
async fn read_hooks_a_refused_delete_still_logs_its_result_and_frees_the_limiter() {
    let server = state_for(&master_config());
    let refusing: Arc<dyn ProxyCallback> = Arc::new(RefusingCallback);
    production_hooks(&server, Vec::new(), vec![CallbackEntry::Built(refusing)]).await;
    let logger = Arc::new(CallDetailsLogger::default());
    register_logger(&server, &logger);
    let limiter = server.shared.proxy_logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("read-call"));
    let answer = delete_on(&server).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    drain_tasks(&server).await;
    // the failure answer went out first, and the provider's delete result still reached the success loggers
    let call = logged_delete(&logger);
    assert!(!call.call_details.contains_key(NO_UPSTREAM_LLM_CALL_KEY));
    assert!(limiter.stashes.is_empty());
}

// a registered callback whose post-call success hook refuses, run by the production hooks service
struct RefusingCallback;

#[async_trait]
impl ProxyCallback for RefusingCallback {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.post_call.success = true;
        hooks
    }

    fn class_name(&self) -> &str {
        "RefusingCallback"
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

    async fn post_call_success(
        &self,
        _data: &mut JsonMap,
        _key: Option<&UserAPIKeyAuth>,
        _response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        Err(refusal())
    }
}

#[rstest]
#[case::delete(FakeReply::Delete, Method::DELETE)]
#[case::cancel(FakeReply::Cancel, Method::POST)]
#[tokio::test]
async fn read_hooks_payload_loggers_get_one_event_for_a_mutation(
    #[case] reply: FakeReply,
    #[case] method: Method,
) {
    let rig = rig(reply, no_cache_store());
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&rig.server, &seen);
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    let suffix = if method == Method::POST {
        "/cancel"
    } else {
        ""
    };
    let answer = read(&rig, method, &format!("/v1/responses/{managed}{suffix}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&rig.server).await;
    // a payload logger still gets a delete's event, since the limiter settles its request stash from that payload
    assert_eq!(seen.logged().len(), 1);
}

const CALL_ID_EXCLUDED: &str = "general_settings:\n  master_key: sk-master\n\
    litellm_settings:\n  standard_logging_payload_excluded_fields: [litellm_call_id]\n";

// the limiter's logger reads the call id from the payload, which keeps it for the internal loggers when the config excludes it
#[rstest]
#[case::call_id_logged(master_config())]
#[case::call_id_excluded(config(CALL_ID_EXCLUDED))]
#[tokio::test]
async fn read_hooks_delete_settles_the_limiter_stash_of_its_call(#[case] loaded: Config) {
    let server = state_for(&loaded);
    production_hooks(&server, Vec::new(), Vec::new()).await;
    let limiter = server.shared.proxy_logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("read-call"));
    let answer = delete_on(&server).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&server).await;
    // the post-call hook and the success logger each settle their half of the call's stash
    assert!(limiter.stashes.is_empty());
}

// which hook the stalled hooks hold until released
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stall {
    PostCall,
    Headers,
    Failure,
}

// the inner hooks with one hook held until released, and a signal once the route reached it
pub(super) struct StalledHooks {
    pub(super) inner: Arc<dyn ProxyHooks>,
    pub(super) stall: Stall,
    pub(super) reached: Arc<Notify>,
    pub(super) release: Arc<Notify>,
}

impl ProxyHooks for StalledHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        self.inner.pre_call_hook(call)
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        self.inner.during_call_hook(call)
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: HookSuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.stalled(Stall::PostCall, self.inner.post_call_success_hook(call))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.stalled(Stall::Failure, self.inner.post_call_failure_hook(input))
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        let headers = self.inner.post_call_response_headers_hook(call);
        self.stalled(Stall::Headers, headers)
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.inner.set_prompt_templates(templates);
    }
}

impl StalledHooks {
    // the inner hook's answer, held once the route reached the stalled hook until the case releases it
    fn stalled<'call, Output>(
        &'call self,
        hook: Stall,
        recorded: BoxFuture<'call, Output>,
    ) -> BoxFuture<'call, Output>
    where
        Output: Send + 'call,
    {
        if self.stall != hook {
            return recorded;
        }
        self.reached.notify_one();
        Box::pin(async move {
            self.release.notified().await;
            recorded.await
        })
    }
}

type StalledRead<'rig> = Pin<Box<dyn Future<Output = Answer> + 'rig>>;

// the read under the stalled hooks until it reached the stalled one; dropping what is left is a client that went away
async fn read_until_stalled(rig: &Rig, stall: Stall) -> StalledRead<'_> {
    let reached = Arc::new(Notify::new());
    let stalled = StalledHooks {
        inner: Arc::<RecordingProxyHooks>::clone(&rig.test.hooks),
        stall,
        reached: Arc::clone(&reached),
        release: Arc::new(Notify::new()),
    };
    install_hooks_service(&rig.test.logging, Arc::new(stalled));
    let request: StalledRead<'_> = Box::pin(get(rig));
    let Either::Right(((), stalled_request)) = select(request, Box::pin(reached.notified())).await
    else {
        panic!("the stalled hook let the read answer");
    };
    stalled_request
}

// a client that goes away keeps an answer wrapper_async already logged, and a deferred one once the post-call hook returned Ok
#[rstest]
#[case::unguarded_in_post_call(false, Stall::PostCall, 0, 1)]
#[case::unguarded_in_headers(false, Stall::Headers, 1, 1)]
#[case::guarded_in_post_call(true, Stall::PostCall, 0, 0)]
#[case::guarded_in_headers(true, Stall::Headers, 1, 1)]
#[tokio::test]
async fn read_hooks_a_dropped_request_still_logs_the_answer_it_was_owed(
    #[case] guarded: bool,
    #[case] stall: Stall,
    #[case] stalled: usize,
    #[case] logged: usize,
) {
    let rig = rig(FakeReply::Get, no_cache_store());
    guard_post_call(&rig.server.shared.proxy_logging, guarded);
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&rig.server, &seen);
    let stalled_request = read_until_stalled(&rig, stall).await;
    // the log waits on the post-call hook, and once it returned Ok the log goes out while the headers callback still runs
    timeout(Duration::from_secs(10), async {
        while seen.logged().len() < stalled {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(seen.logged().len(), stalled);
    drop(stalled_request);
    drain_tasks(&rig.server).await;
    assert_eq!(seen.logged().len(), logged);
}

// a read dropped before its post-call or failure hook settled frees its parallel slot and stash, as a dropped stream does
#[rstest]
#[case::in_post_call(Stall::PostCall)]
#[case::in_failure_hook(Stall::Failure)]
#[tokio::test]
async fn read_hooks_a_dropped_read_frees_the_limiter_stash_it_holds(#[case] stall: Stall) {
    let rig = rig(FakeReply::Get, no_cache_store());
    let _limiter_hook = install_v3_limiter(&rig.server);
    if stall == Stall::Failure {
        rig.test.hooks.set_success(Err(refusal()));
    }
    let limiter = rig.server.shared.proxy_logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("read-call"));
    let stalled_request = read_until_stalled(&rig, stall).await;
    drop(stalled_request);
    drain_tasks(&rig.server).await;
    // the success log settled its half, and the drop released the half the hook never reached
    assert!(limiter.stashes.is_empty());
}

// the failure path writes into the read's call details, and the success log of a refused read reads them as the provider left them
#[tokio::test]
async fn read_hooks_a_refused_read_logs_over_the_call_details_the_provider_left() {
    let rig = rig(FakeReply::Get, no_cache_store());
    rig.test.hooks.set_success(Err(refusal()));
    let logger = Arc::new(CallDetailsLogger::default());
    record_successes(&rig.server, &logger);
    let stalled_request = read_until_stalled(&rig, Stall::Failure).await;
    let handed = rig.test.hooks.failure_logging();
    let [failure_logging] = handed.as_slice() else {
        panic!("the failure hook got {} logging objects", handed.len());
    };
    failure_logging.mark_no_upstream_llm_call();
    drop(stalled_request);
    drain_tasks(&rig.server).await;
    let calls = logger.calls.lock().unwrap().clone();
    let [Some(call)] = calls.as_slice() else {
        panic!("the success log ran {} times", calls.len());
    };
    assert!(!call.call_details.contains_key(NO_UPSTREAM_LLM_CALL_KEY));
}

#[tokio::test]
async fn read_hooks_get_headers_read_the_hooks_hidden_header_and_the_logged_deployment() {
    let rig = routed_rig(FakeReply::Get, None);
    install_writing(&rig, "{}");
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::OK);
    // the hook was handed the deployment id and wrote a header back into the hidden params
    assert_eq!(
        answer.header("x-hooked-model-id").as_deref(),
        Some("dep-read")
    );
    // the headers callback read the same deployment from the hidden params the client body leaves out
    let deployment = answer.header("x-headers-model-id");
    assert_eq!(deployment.as_deref(), Some("dep-read"));
    assert_eq!(
        answer.header("x-litellm-model-name").as_deref(),
        Some("openai/gpt-4o-mini")
    );
    assert!(answer.json().get("_hidden_params").is_none());
}

#[tokio::test]
async fn read_hooks_get_bills_and_attaches_the_recorded_guardrail() {
    let rig = rig(FakeReply::Get, no_cache_store());
    let recorded = r#"{"include_guardrail_response": true, "standard_logging_guardrail_information": [
        {"guardrail_name": "read-guard", "guardrail_cost": 0.25, "match": "secret"}]}"#;
    install_writing(&rig, recorded);
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.header("x-litellm-response-cost").as_deref(),
        Some("0.25")
    );
    assert_eq!(
        answer.header("x-litellm-key-spend").as_deref(),
        Some("0.25")
    );
    let body = answer.json();
    assert_eq!(
        body["guardrail_information"][0]["guardrail_name"],
        "read-guard"
    );
    assert!(!body.to_string().contains("secret"), "{body}");
}

#[tokio::test]
async fn read_hooks_get_attaches_an_empty_guardrail_record_when_asked() {
    let rig = rig(FakeReply::Get, no_cache_store());
    install_writing(&rig, r#"{"include_guardrail_response": true}"#);
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["guardrail_information"], json!([]));
}

#[rstest]
#[case::guarded_hook_ok(true, false, StatusCode::OK, 1)]
#[case::guarded_hook_raises(true, true, StatusCode::FORBIDDEN, 0)]
#[case::unguarded_hook_raises(false, true, StatusCode::FORBIDDEN, 1)]
#[case::unguarded_hook_ok(false, false, StatusCode::OK, 1)]
#[tokio::test]
async fn read_hooks_success_log_waits_for_the_post_call_hook_when_a_guardrail_defers_it(
    #[case] guarded: bool,
    #[case] raises: bool,
    #[case] status: StatusCode,
    #[case] logged: usize,
) {
    let rig = rig(FakeReply::Get, no_cache_store());
    guard_post_call(&rig.server.shared.proxy_logging, guarded);
    let entry = json!([{"guardrail_name": "post-call-guard", "guardrail_status": "success"}]);
    let scripted = ScriptedHooks {
        inner: Arc::clone(&rig.test.hooks),
        during_delay: Duration::ZERO,
        guardrail_entry: Some(entry),
    };
    install_hooks_service(&rig.test.logging, Arc::new(scripted));
    if raises {
        rig.test.hooks.set_success(Err(refusal()));
    }
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&rig.server, &seen);
    let answer = get(&rig).await;
    assert_eq!(answer.status, status);
    drain_tasks(&rig.server).await;
    let entries = seen.logged();
    assert_eq!(entries.len(), logged);
    if guarded && !raises {
        // the payload was built after the hook wrote its entry, so the log came after the hook
        assert_eq!(entries[0].guardrails, [String::from("post-call-guard")]);
        assert_eq!(entries[0].call_id, "read-call");
    }
}

#[tokio::test]
async fn read_hooks_polling_id_runs_no_hook() {
    let cache = Arc::new(MemoryCache::default());
    let polling_id = "litellm_poll_hooks";
    cache.seed(polling_id, &record_for(polling_id, "in_progress"));
    let rig = rig(FakeReply::Get, memory_store(cache));
    let answer = read(&rig, Method::GET, &format!("/v1/responses/{polling_id}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&rig.server).await;
    let calls = rig.test.hooks.calls();
    assert!(calls.during.is_empty());
    assert_eq!((calls.successes, calls.headers, calls.failures), (0, 0, 0));
    assert!(rig.test.statuses.statuses().is_empty());
    assert!(rig.fake.calls().is_empty());
}

struct ChangedCallId {
    replacement: Json,
    events: AtomicUsize,
}

#[async_trait]
impl CallbackLogger for ChangedCallId {
    fn callback_name(&self) -> &'static str {
        "changed_call_id"
    }

    async fn async_logging_hook<'logger, 'call>(
        &'logger self,
        call: LoggingHookCall<'call>,
    ) -> Result<(), LoggerError> {
        call.kwargs
            .insert(String::from("litellm_call_id"), self.replacement.clone());
        Ok(())
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.events.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[rstest]
#[case::failed_build(Json::Bool(false), 0)]
#[case::rewritten_id(Json::Text(String::from("other-call")), 1)]
#[tokio::test]
async fn read_hooks_delete_settles_the_original_call_after_a_logging_hook(
    #[case] changed: Json,
    #[case] events: usize,
) {
    let server = state_for(&config(CALL_ID_EXCLUDED));
    production_hooks(&server, Vec::new(), Vec::new()).await;
    let logger = Arc::new(ChangedCallId {
        replacement: changed,
        events: AtomicUsize::default(),
    });
    let details = Arc::new(CallDetailsLogger::default());
    register_logger(&server, &logger);
    register_logger(&server, &details);
    let limiter = server.shared.proxy_logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("read-call"));
    let answer = delete_on(&server).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&server).await;
    assert!(limiter.stashes.is_empty());
    assert_eq!(logger.events.load(Ordering::Acquire), events);
    let call = logged_delete(&details);
    assert_eq!(
        call.call_details.get("litellm_call_id"),
        Some(&logger.replacement)
    );
}
