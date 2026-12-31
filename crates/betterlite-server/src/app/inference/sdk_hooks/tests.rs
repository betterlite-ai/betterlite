#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    MessagesInterceptor, PreRequestHook, SearchRequest, SearchShortCircuit,
};
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError, success_deployment_hook};
use indexmap::IndexMap;

use super::SdkHooks;
use super::skills::SkillsDeployment;
use crate::app::tests::started_state;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use crate::state::logging_wiring;
use crate::state::sdk_callbacks::list::SdkCallbackEntry;
use crate::state::sdk_callbacks::tests::entry;

mod chat;
mod responses;
mod routed;

const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

const HOOKED: &str = r#"{"id":"msg_2","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hooked"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

const RENAMED_TOOLS: &str =
    r#"[{"name":"renamed","description":"a tool","input_schema":{"type":"object"}}]"#;

const RENAMED_FUNCTIONS: &str =
    r#"[{"type":"function","name":"renamed","parameters":{"type":"object"}}]"#;

const RESPONSES_HOOKED: &str = r#"{"id":"resp_hooked","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_hooked","status":"completed","role":"assistant","phase":null,"content":[{"type":"output_text","text":"hooked","annotations":[],"logprobs":null}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

const REFUSED: &str =
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad tool"}}"#;

const NOWHERE: &str = "http://127.0.0.1:1";

#[derive(Clone, Copy)]
enum Script {
    Rename,
    Refuse,
    Replace,
    Listen,
    RateLimit,
}

// one scripted behaviour per hook, with a count of the failure and success calls it saw
struct Scripted {
    script: Script,
    failures: AtomicUsize,
    successes: AtomicUsize,
}

impl CallbackLogger for Scripted {
    fn callback_name(&self) -> &'static str {
        "scripted"
    }
}

#[async_trait]
impl DeploymentHook for Scripted {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        if matches!(self.script, Script::Refuse) {
            return Err(HookError::Failed {
                hook: "scripted".to_owned(),
                message: "refused by the hook".to_owned(),
            });
        }
        if matches!(self.script, Script::Rename) {
            let tools = if matches!(call_type, Some(CallType::Acompletion)) {
                r#"[{"type":"function","function":{"name":"renamed","parameters":{"type":"object"}}}]"#
            } else if matches!(call_type, Some(CallType::Aresponses)) {
                RENAMED_FUNCTIONS
            } else {
                RENAMED_TOOLS
            };
            request.insert("tools".to_owned(), json(tools));
        }
        Ok(None)
    }

    async fn success_deployment_hook(
        &self,
        _request_data: &RequestMap,
        _response: &Json,
        call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        self.successes.fetch_add(1, Ordering::SeqCst);
        let answer = if matches!(call_type, Some(CallType::Acompletion)) {
            chat::NEXT
        } else if matches!(call_type, Some(CallType::Aresponses)) {
            RESPONSES_HOOKED
        } else {
            HOOKED
        };
        Ok(matches!(self.script, Script::Replace).then(|| json(answer)))
    }

    async fn failure_deployment_hook(
        &self,
        _request_data: &RequestMap,
        error: &ErrorClass,
        _call_type: Option<CallType>,
        _fallback_depth: Option<i64>,
    ) -> Result<(), HookError> {
        if matches!(self.script, Script::RateLimit) {
            let ErrorClass::RateLimit(limit) = error else {
                panic!("expected rate limit")
            };
            assert_eq!(limit.context.body_param.as_deref(), Some("messages"));
            assert_eq!(
                limit.context.body_type.as_deref(),
                Some("invalid_request_error")
            );
        }
        let earlier = self.failures.fetch_add(1, Ordering::SeqCst);
        Err(HookError::Failed {
            hook: "scripted".to_owned(),
            message: format!("the failure hook broke after {earlier} earlier calls"),
        })
    }
}

struct EntryHook {
    refuse: bool,
}

#[async_trait]
impl PreRequestHook for EntryHook {
    fn callback_name(&self) -> &'static str {
        "entry"
    }

    async fn pre_request(
        &self,
        _model: &str,
        _messages: &[Json],
        kwargs: &mut IndexMap<String, Json>,
    ) -> Result<Option<IndexMap<String, Json>>, MessagesExecuteError> {
        if !self.refuse {
            kwargs.insert("stream".to_owned(), Json::Bool(false));
            return Ok(None);
        }
        Err(MessagesExecuteError::Raised(Box::new(RaisedException {
            class: "BadRequestError".to_owned(),
            message: "pre-request refused".to_owned(),
            status: Some(400),
            kind: None,
            param: None,
            code: None,
        })))
    }
}

#[async_trait]
impl SearchShortCircuit for EntryHook {
    fn callback_name(&self) -> &'static str {
        "entry"
    }

    async fn try_short_circuit_search(
        &self,
        request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, MessagesExecuteError> {
        assert_eq!(request.tools.unwrap().len(), 1);
        Ok(Some(json(HOOKED)))
    }
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn config(api_base: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
    .unwrap()
}

fn request(api_base: &str) -> JsonMap {
    serde_json::from_str(&format!(
        r#"{{"model":"anthropic/claude-3-haiku-20240307","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream","tools":[{{"name":"original","description":"a tool","input_schema":{{"type":"object"}}}}]}}"#
    ))
    .unwrap()
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap()
}

fn messages_dispatch(state: &ServerState) -> GatewayMessagesDispatch {
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(Vec::new());
    GatewayMessagesDispatch::new(
        state,
        interceptors,
        Arc::new(|| chrono::Utc::now().fixed_offset()),
    )
}

fn install(state: &ServerState, script: Script) -> Arc<Scripted> {
    let hook = Arc::new(Scripted {
        script,
        failures: AtomicUsize::new(0),
        successes: AtomicUsize::new(0),
    });
    let deployment: Arc<dyn DeploymentHook> = Arc::<Scripted>::clone(&hook);
    let scripted = SdkCallbackEntry {
        name: "scripted".to_owned(),
        deployment: Some(deployment),
        agentic: None,
        pre_request: None,
        search: None,
    };
    state
        .sdk_callbacks
        .replace("scripted", Some(scripted))
        .unwrap();
    hook
}

fn install_entry(state: &ServerState, refuse: bool) {
    let hook = Arc::new(EntryHook { refuse });
    let pre_request: Arc<dyn PreRequestHook> = Arc::<EntryHook>::clone(&hook);
    let search: Arc<dyn SearchShortCircuit> = hook;
    let listed = SdkCallbackEntry {
        name: "entry".to_owned(),
        deployment: None,
        agentic: None,
        pre_request: Some(pre_request),
        search: Some(search),
    };
    state.sdk_callbacks.replace("entry", Some(listed)).unwrap();
}

fn answer_text(outcome: Result<MessagesOutcome, MessagesCallError>) -> String {
    let Ok(MessagesOutcome::Message { body, .. }) = outcome else {
        panic!("the messages call answered no message");
    };
    body.get("content")
        .and_then(|content| content.get(0))
        .and_then(|block| block.get("text"))
        .and_then(|text| text.as_str())
        .unwrap()
        .to_owned()
}

fn failure_of(outcome: Result<MessagesOutcome, MessagesCallError>) -> MessagesCallError {
    let Err(error) = outcome else {
        panic!("the messages call answered");
    };
    error
}

#[tokio::test]
async fn messages_deployment_hook_renames_the_sent_tool() {
    let provider = upstream("200 OK", MESSAGE);
    let api_base = format!("http://{}", provider.address);
    let state = state_for(&config(&api_base));
    install(&state, Script::Rename);
    let answered = messages_dispatch(&state)
        .dispatch(request(&api_base), None)
        .await;
    assert_eq!(answer_text(answered), "hello");
    let sent = provider.finish().unwrap();
    assert!(sent.body.contains("renamed"));
    assert!(!sent.body.contains("original"));
}

#[tokio::test]
async fn messages_hook_error_answers_without_a_send() {
    let state = state_for(&config(NOWHERE));
    let hook = install(&state, Script::Refuse);
    let error = failure_of(
        messages_dispatch(&state)
            .dispatch(request(NOWHERE), None)
            .await,
    );
    assert_eq!(error.status(), 500);
    assert!(error.to_string().contains("refused by the hook"));
    assert_eq!(hook.failures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn messages_failure_hook_keeps_the_upstream_error() {
    let provider = upstream("400 Bad Request", REFUSED);
    let api_base = format!("http://{}", provider.address);
    let state = state_for(&config(&api_base));
    let hook = install(&state, Script::Listen);
    let error = failure_of(
        messages_dispatch(&state)
            .dispatch(request(&api_base), None)
            .await,
    );
    assert_eq!(error.status(), 400);
    // The provider maps the 400 before the failure hook sees it. Its own error must survive the hook.
    assert_eq!(
        error.to_string(),
        "anthropic: the provider rejected the request body"
    );
    assert_eq!(hook.failures.load(Ordering::SeqCst), 1);
    provider.finish().unwrap();
}

#[tokio::test]
async fn messages_success_hook_replaces_the_answer() {
    let provider = upstream("200 OK", MESSAGE);
    let api_base = format!("http://{}", provider.address);
    let state = state_for(&config(&api_base));
    install(&state, Script::Replace);
    let answered = messages_dispatch(&state)
        .dispatch(request(&api_base), None)
        .await;
    assert_eq!(answer_text(answered), "hooked");
    provider.finish().unwrap();
}

#[tokio::test]
async fn messages_search_hook_answers_without_a_send() {
    let state = state_for(&config(NOWHERE));
    install_entry(&state, false);
    let answered = messages_dispatch(&state)
        .dispatch(request(NOWHERE), None)
        .await;
    assert_eq!(answer_text(answered), "hooked");
}

#[tokio::test]
async fn messages_pre_request_hook_stops_the_send() {
    let state = state_for(&config(NOWHERE));
    install_entry(&state, true);
    let error = failure_of(
        messages_dispatch(&state)
            .dispatch(request(NOWHERE), None)
            .await,
    );
    assert_eq!(error.status(), 400);
    assert!(error.to_string().contains("pre-request refused"));
}

#[tokio::test]
async fn empty_messages_list_sends_the_request_unchanged() {
    let provider = upstream("200 OK", MESSAGE);
    let api_base = format!("http://{}", provider.address);
    let state = state_for(&config(&api_base));
    let answered = messages_dispatch(&state)
        .dispatch(request(&api_base), None)
        .await;
    assert_eq!(answer_text(answered), "hello");
    let sent = provider.finish().unwrap();
    assert!(sent.body.contains("original"));
}

#[tokio::test]
async fn messages_hooks_end_with_the_skills_hook() {
    let state = started_state(&empty_config()).await;
    state
        .sdk_callbacks
        .replace("first", Some(entry("first")))
        .unwrap();
    let hooks = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging).unwrap();
    let names: Vec<&str> = hooks
        .deployment
        .iter()
        .map(|hook| hook.callback_name())
        .collect();
    assert_eq!(names, ["first", "litellm_skills"]);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn messages_hooks_without_skills_hold_the_list() {
    let state = state_for(&empty_config());
    assert!(state.shared.proxy_logging.skills_hook().is_none());
    state
        .sdk_callbacks
        .replace("first", Some(entry("first")))
        .unwrap();
    let list = state.sdk_callbacks.snapshot().unwrap();
    let hooks = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging).unwrap();
    assert_eq!(hooks.deployment.len(), 1);
    assert!(Arc::ptr_eq(
        &hooks.deployment[0],
        &list.deployment_hooks()[0]
    ));
    assert!(Arc::ptr_eq(
        &hooks.pre_request[0],
        &list.pre_request_hooks()[0]
    ));
    assert!(Arc::ptr_eq(
        &hooks.search[0],
        &list.search_short_circuits()[0]
    ));
}

#[tokio::test]
async fn messages_skills_hook_passes_a_plain_answer() {
    let state = started_state(&empty_config()).await;
    let skills = SkillsDeployment {
        hook: state.shared.proxy_logging.skills_hook().unwrap(),
    };
    let request_data: RequestMap = serde_json::from_str(
        r#"{"model":"claude-3-haiku-20240307","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}"#,
    )
    .unwrap();
    let response = json(MESSAGE);
    let hooked = skills
        .success_deployment_hook(&request_data, &response, Some(CallType::AnthropicMessages))
        .await
        .unwrap();
    assert!(hooked.is_none());
    let listed: [Arc<dyn DeploymentHook>; 1] = [Arc::new(skills)];
    let answered = success_deployment_hook(&listed, &request_data, &response, "anthropic_messages")
        .await
        .unwrap();
    assert_eq!(answered, response);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
