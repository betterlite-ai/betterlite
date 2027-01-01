use super::{ErrorClass, direct::advisor_fixture, upstream};
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use axum::http::StatusCode;
use betterlite_error::error::details::ResponseDetails;
use betterlite_sdk::router_call_contract::error::FailureCause;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tower::ServiceExt as _;

use async_trait::async_trait;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use betterlite_sdk::router_generic::ports::{MessagesEntry, MessagesEntryCall};
use rstest::rstest;

use super::chat::{Mode, probe};
use super::{
    EntryHook, HOOKED, Json, MESSAGE, MessagesExecuteError, PreRequestHook, Script,
    SdkCallbackEntry, SearchRequest, SearchShortCircuit, install, install_entry, json,
};
use crate::app::inference::router_calls::router_calls;
use crate::cache_settings_update::manager::CacheParams;
use crate::messages_call::cached::routed::CachedMessagesEntry;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const ARGS: &str = r#"{"model":"anthropic/claude-3-haiku-20240307","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream","caching":true,"tools":[{"name":"original","description":"a tool","input_schema":{"type":"object"}}]}"#;

const RENAMED_ARGS: &str = r#"{"model":"anthropic/claude-3-haiku-20240307","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream","caching":true,"tools":[{"name":"renamed","description":"a tool","input_schema":{"type":"object"}}]}"#;

// one deployment's call: it keeps the kwargs it was sent, then answers the message or fails
struct Deployment {
    sent: Mutex<Vec<RequestMap>>,
    fails: bool,
}

#[async_trait]
impl GenericCallExecutor for Deployment {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let second = request.args.contains_key("_agentic_loop_depth");
        let body = if second { HOOKED } else { MESSAGE };
        self.sent.lock().unwrap().push(request.args);
        if self.fails {
            let refused = plain_error("the upstream refused the message");
            return Err(GenericError::from(refused));
        }
        Ok(GenericOutcome::Json(json(body)))
    }
}

// B312's walk: the first attempt, then on a fallback a second hop after a reload took the scripted hook out of the list
struct Walk {
    state: Arc<ServerState>,
    fallback: bool,
}

#[async_trait]
impl MessagesEntry for Walk {
    async fn with_streaming_fallbacks(
        &self,
        call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        let first = GenericRequest {
            call_type: call.request.call_type.clone(),
            args: call.request.args.clone(),
            logging: None,
            caller: None,
        };
        let answered = call.executor.call(first).await;
        if !self.fallback {
            return answered;
        }
        self.state.sdk_callbacks.replace("scripted", None).unwrap();
        call.executor.call(call.request).await
    }
}

fn deployment(fails: bool) -> Arc<Deployment> {
    Arc::new(Deployment {
        sent: Mutex::new(Vec::new()),
        fails,
    })
}

// one Messages request through the cache entry the router's anthropic_messages walk goes through
async fn walked(
    state: &Arc<ServerState>,
    called: &Arc<Deployment>,
    args: &str,
    fallback: bool,
) -> Result<GenericOutcome, GenericError> {
    let calls = router_calls(state).unwrap();
    let walk = Walk {
        state: Arc::clone(state),
        fallback,
    };
    let entry = CachedMessagesEntry::new(state, walk);
    let executor: Arc<dyn GenericCallExecutor> = Arc::<Deployment>::clone(called);
    let call = MessagesEntryCall {
        router: calls.generic.as_ref(),
        executor,
        request: GenericRequest {
            call_type: ANTHROPIC_MESSAGES.to_owned(),
            args: serde_json::from_str(args).unwrap(),
            logging: None,
            caller: None,
        },
    };
    entry.with_streaming_fallbacks(call).await
}

fn answered_text(answered: Result<GenericOutcome, GenericError>) -> String {
    let Ok(GenericOutcome::Json(body)) = answered else {
        panic!("the routed attempt answered no message");
    };
    serde_json::to_string(&body).unwrap()
}

fn tools_sent(called: &Deployment, attempt: usize) -> String {
    let sent = called.sent.lock().unwrap();
    serde_json::to_string(&sent[attempt].get("tools")).unwrap()
}

#[tokio::test]
async fn messages_routed_hook_renames_the_sent_tool() {
    let state = state_for(&empty_config());
    install(&state, Script::Rename);
    let called = deployment(false);
    let answered = walked(&state, &called, ARGS, false).await;
    assert!(answered_text(answered).contains("hello"));
    let tools = tools_sent(&called, 0);
    assert!(tools.contains("renamed"), "{tools}");
    assert!(!tools.contains("original"), "{tools}");
    assert!(called.sent.lock().unwrap()[0].contains_key("api_key"));
}

#[tokio::test]
async fn messages_routed_hook_error_skips_the_send() {
    let state = state_for(&empty_config());
    let hook = install(&state, Script::Refuse);
    let called = deployment(false);
    let Err(error) = walked(&state, &called, ARGS, false).await else {
        panic!("the refused attempt answered");
    };
    assert!(error.to_string().contains("refused by the hook"), "{error}");
    assert!(called.sent.lock().unwrap().is_empty());
    assert!(hook.failures.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_routed_failure_hook_keeps_the_error() {
    let state = state_for(&empty_config());
    let hook = install(&state, Script::Listen);
    let Err(error) = walked(&state, &deployment(true), ARGS, false).await else {
        panic!("the failed attempt answered");
    };
    let message = error.to_string();
    assert!(
        message.contains("the upstream refused the message"),
        "{message}"
    );
    assert_eq!(hook.failures.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn messages_routed_success_hook_replaces_the_answer() {
    let state = state_for(&empty_config());
    let hook = install(&state, Script::Replace);
    let answered = walked(&state, &deployment(false), ARGS, false).await;
    assert!(answered_text(answered).contains("hooked"));
    assert_eq!(hook.successes.load(Ordering::SeqCst), 1);
}

// the request read the list once, so the hop after a reload still runs the hook the first attempt ran
#[tokio::test]
async fn messages_routed_fallback_hop_keeps_the_first_list() {
    let state = state_for(&empty_config());
    install(&state, Script::Rename);
    let called = deployment(false);
    let answered = walked(&state, &called, ARGS, true).await;
    assert!(answered_text(answered).contains("hello"));
    assert_eq!(called.sent.lock().unwrap().len(), 2);
    let tools = tools_sent(&called, 1);
    assert!(tools.contains("renamed"), "{tools}");
}

// the pre-call hooks run before the lookup, so a request they rename to a stored one is a hit, and a hit runs no success hook
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_routed_hit_runs_no_success_hook() {
    let state = state_for(&empty_config());
    let params: CacheParams = serde_json::from_str(r#"{"type": "local"}"#).unwrap();
    let opened = state.shared.cache_reinit.init_cache_usage(&params).unwrap();
    assert!(opened.is_none());
    let hook = install(&state, Script::Rename);
    let called = deployment(false);
    let first = walked(&state, &called, ARGS, false).await;
    assert!(answered_text(first).contains("hello"));
    state.shared.cache_writes.wait_idle().await;
    let second = walked(&state, &called, RENAMED_ARGS, false).await;
    assert!(answered_text(second).contains("hello"));
    assert_eq!(called.sent.lock().unwrap().len(), 1);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn empty_messages_routed_input_goes_out_unchanged() {
    let state = state_for(&empty_config());
    let called = deployment(false);
    let answered = walked(&state, &called, ARGS, false).await;
    assert!(answered_text(answered).contains("hello"));
    assert_eq!(called.sent.lock().unwrap().len(), 1);
    let tools = tools_sent(&called, 0);
    assert!(tools.contains("original"), "{tools}");
}

#[rstest]
#[case::search(false)]
#[case::refuse(true)]
#[tokio::test]
async fn messages_routed_entry(#[case] refuse: bool) {
    let state = state_for(&empty_config());
    install_entry(&state, refuse);
    let called = deployment(false);
    let result = walked(&state, &called, ARGS, false).await;
    if refuse {
        let Err(error) = result else {
            panic!("expected a refusal")
        };
        assert!(error.to_string().contains("pre-request refused"));
    } else {
        assert!(answered_text(result).contains("hooked"));
    }
    assert!(called.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_routed_gate() {
    let state = state_for(&empty_config());
    let gate = probe(&state, Mode::Messages);
    let called = deployment(false);
    let answer = walked(&state, &called, ARGS, false).await;
    assert!(answered_text(answer).contains("hooked"));
    assert_eq!(gate.gates.load(Ordering::SeqCst), 2);
    let sent = called.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[1]["messages"],
        json(r#"[{"role":"user","content":"patched"}]"#)
    );
    assert_eq!(sent[1]["max_tokens"], json("16"));
    assert_eq!(sent[1]["_agentic_loop_depth"], json("1"));
}

#[rstest]
#[case::continuation(true)]
#[case::plain(false)]
#[tokio::test]
async fn stream_routed_messages(#[case] follow: bool) {
    let state = state_for(&empty_config());
    let called = deployment(false);
    let gate = follow.then(|| probe(&state, Mode::Messages));
    let args = ARGS.replacen(
        '{',
        r#"{"_websearch_interception_converted_stream":true,"#,
        1,
    );
    let Ok(GenericOutcome::Stream(mut events)) = walked(&state, &called, &args, false).await else {
        panic!("expected a stream")
    };
    assert!(events.hidden_params().is_empty());
    let mut body = String::new();
    while let Some(event) = events.next_chunk().await.unwrap() {
        assert!(!event.is_empty());
        assert!(!body.contains("message_stop"));
        body.push_str(&String::from_utf8(event).unwrap());
    }
    assert!(body.contains("message_start") && body.contains("message_stop"));
    if let Some(callback) = gate {
        assert!(body.contains("hooked"));
        assert_eq!(callback.gates.load(Ordering::SeqCst), 2);
    } else {
        assert!(body.contains("hello"));
    }
    events.close().await;
}

enum EntryScript {
    Partial,
    Window,
}

#[async_trait]
impl PreRequestHook for EntryScript {
    fn callback_name(&self) -> &'static str {
        match self {
            Self::Partial => "partial",
            Self::Window => "window",
        }
    }

    async fn pre_request(
        &self,
        model: &str,
        _messages: &[Json],
        kwargs: &mut RequestMap,
    ) -> Result<Option<RequestMap>, MessagesExecuteError> {
        match self {
            Self::Window if model.contains("haiku") => Err(window_error(model)),
            Self::Window => Ok(None),
            Self::Partial => {
                assert_eq!(
                    kwargs["litellm_params"],
                    json(r#"{"custom_llm_provider":"anthropic"}"#)
                );
                assert!(!kwargs.contains_key("max_tokens"));
                let stream = ("stream".to_owned(), Json::Bool(false));
                Ok(Some(RequestMap::from([stream])))
            }
        }
    }
}

#[tokio::test]
async fn messages_partial_entry() {
    let state = state_for(&empty_config());
    let partial = SdkCallbackEntry {
        name: "partial".to_owned(),
        pre_request: Some(Arc::new(EntryScript::Partial)),
        deployment: None,
        search: None,
        agentic: None,
    };
    state
        .sdk_callbacks
        .replace("partial", Some(partial))
        .unwrap();
    let called = deployment(false);
    let args = ARGS.replacen('{', r#"{"system":"keep","stream":true,"#, 1);
    let answer = walked(&state, &called, &args, false).await;
    assert!(answered_text(answer).contains("hello"));
    let sent = called.sent.lock().unwrap();
    assert_eq!(sent[0]["max_tokens"], json("16"));
    assert_eq!(sent[0]["system"], json(r#""keep""#));
    assert_eq!(sent[0]["stream"], Json::Bool(false));
    assert!(sent[0].contains_key("tools"));
}

#[tokio::test]
async fn messages_search_only_entry() {
    let state = state_for(&empty_config());
    let hook = SdkCallbackEntry {
        name: "search".to_owned(),
        deployment: None,
        agentic: None,
        pre_request: None,
        search: Some(Arc::new(EntryHook { refuse: false })),
    };
    state.sdk_callbacks.replace("search", Some(hook)).unwrap();
    let called = deployment(false);
    let answer = walked(&state, &called, ARGS, false).await;
    assert!(answered_text(answer).contains("hooked"));
    assert!(called.sent.lock().unwrap().is_empty());
}

fn window_error(model: &str) -> MessagesExecuteError {
    let details = ResponseDetails::for_provider(
        "window exceeded".to_owned(),
        Some(model.to_owned()),
        "anthropic",
    );
    let class = ErrorClass::ContextWindowExceeded(Box::new(details));
    MessagesExecuteError::Classified(Box::new(class))
}

struct WindowSearch;

#[async_trait]
impl SearchShortCircuit for WindowSearch {
    fn callback_name(&self) -> &str {
        "window"
    }

    async fn try_short_circuit_search(
        &self,
        request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, MessagesExecuteError> {
        Err(window_error(request.model))
    }
}

fn install_window(state: &ServerState, search: bool) {
    let entry = SdkCallbackEntry {
        name: "window".to_owned(),
        pre_request: (!search).then_some(Arc::new(EntryScript::Window)),
        deployment: None,
        search: search.then_some(Arc::new(WindowSearch)),
        agentic: None,
    };
    state.sdk_callbacks.replace("window", Some(entry)).unwrap();
}

#[rstest]
#[case::pre_request(false)]
#[case::search(true)]
#[tokio::test]
async fn messages_window_cause(#[case] search: bool) {
    let state = state_for(&empty_config());
    install_window(&state, search);
    let called = deployment(false);
    let Err(GenericError::Failed(failure)) = walked(&state, &called, ARGS, false).await else {
        panic!("expected a typed error");
    };
    let FailureCause::Messages { class, error } = failure.cause else {
        panic!("expected a Messages cause");
    };
    assert!(matches!(class, ErrorClass::ContextWindowExceeded(_)));
    assert!(
        matches!(error.as_ref(), MessagesExecuteError::Classified(original) if original.as_ref() == &class)
    );
    assert!(called.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_window_fallback() {
    let provider = upstream("200 OK", MESSAGE);
    let extra = format!(
        "  - model_name: long\n    litellm_params: {{model: anthropic/claude-sonnet-4-20250514, api_key: sk-test, api_base: 'http://{}'}}\nrouter_settings:\n  num_retries: 0\n  context_window_fallbacks: [{{routed: [long]}}]\n",
        provider.address
    );
    let (app, state, _tracking) = hooked_app(
        "anthropic/claude-3-haiku-20240307",
        provider.address,
        &extra,
    )
    .await;
    install_window(&state, false);
    let body =
        r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"max_tokens":12}"#;
    let response = app.oneshot(posted("/v1/messages", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = provider.finish().unwrap();
    assert!(sent.body.contains("claude-sonnet-4-20250514"));
    drain_tasks(&state).await;
}

#[tokio::test]
async fn messages_routed_advisor() {
    let (state, data) = advisor_fixture();
    install_window(&state, false);
    let called = deployment(false);
    let answer = walked(&state, &called, data, false).await;
    assert!(answered_text(answer).contains("accepted"));
    assert!(called.sent.lock().unwrap().is_empty());
}
