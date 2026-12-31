use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{StatusCode as Status, Uri, header::CONTENT_TYPE};
use axum::{Router, body::to_bytes, routing::post};
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap};
use betterlite_core::routes::CallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{
    HOOKED, MESSAGE, Script, SdkHooks, answer_text, install, install_entry, json, messages_dispatch,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::router_completion;
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::state::ServerState;
use crate::state::sdk_callbacks::{Slot, list::SdkCallbackEntry};

const PATH: &str = "/v1/chat/completions";
const ASK: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tools":[{"type":"function","function":{"name":"original","parameters":{"type":"object"}}}],"max_tokens":12}"#;
const FIRST: &str = r#"{"id":"c1","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"}]}"#;
pub(super) const NEXT: &str = r#"{"id":"c2","object":"chat.completion","created":2,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"second","annotations":[{"type":"url_citation","url_citation":{"url":"https://example.org/cite"}}]},"finish_reason":"stop"}]}"#;
const ERROR: &str = r#"{"error":{"message":"bad tool","type":"invalid_request_error","param":"messages","code":null}}"#;

struct Fixture {
    app: Router,
    state: Arc<ServerState>,
    sent: Arc<Mutex<Vec<String>>>,
    address: SocketAddr,
    _tasks: JoinSet<()>,
}

async fn fixture(status: Status) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let provider = Router::new().fallback(post(move |uri: Uri, body: String| async move {
        let mut calls = recorded.lock().unwrap();
        calls.push(body);
        let answer = match (status, calls.len()) {
            (Status::OK, 1) if uri.path() == "/v1/messages" => MESSAGE,
            (Status::OK, _) if uri.path() == "/v1/messages" => HOOKED,
            (Status::OK, 1) => FIRST,
            (Status::OK, _) => NEXT,
            _ => ERROR,
        };
        (status, [(CONTENT_TYPE, "application/json")], answer)
    }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    let extra = format!(
        "  - model_name: messages\n    litellm_params:\n      model: anthropic/claude-sonnet-4-20250514\n      api_key: sk-test\n      api_base: http://{address}\nrouter_settings:\n  num_retries: 0\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n"
    );
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", address, &extra).await;
    Fixture {
        app,
        state,
        sent,
        address,
        _tasks: tasks,
    }
}

impl Fixture {
    async fn post(&self, path: &str, body: &str, status: Status) -> String {
        let response = self.app.clone().oneshot(posted(path, body)).await.unwrap();
        let actual = response.status();
        let mime = response.headers()[CONTENT_TYPE].clone();
        let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let answer = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(actual, status, "{answer}");
        if answer.contains("[DONE]") {
            assert!(mime.to_str().unwrap().starts_with("text/event-stream"));
        }
        drain_tasks(&self.state).await;
        answer
    }
}

const ENGINE: &str = "/engines/routed/chat/completions";
const AZURE: &str = "/openai/deployments/routed/chat/completions";
const REFUSED: Status = Status::INTERNAL_SERVER_ERROR;

#[rstest]
#[case::rename(PATH, Script::Rename, Status::OK, "first")]
#[case::refuse("/chat/completions", Script::Refuse, REFUSED, "refused by the hook")]
#[case::replace(ENGINE, Script::Replace, Status::OK, "second")]
#[case::failed(AZURE, Script::Listen, Status::BAD_REQUEST, "bad tool")]
#[tokio::test]
async fn chat_deployment_hooks(
    #[case] path: &str,
    #[case] script: Script,
    #[case] status: Status,
    #[case] expected: &str,
) {
    let failed = matches!(script, Script::Listen);
    let test = fixture(if failed { status } else { Status::OK }).await;
    let hook = install(&test.state, script);
    let answer = test.post(path, ASK, status).await;
    assert!(answer.contains(expected), "{answer}");
    assert!(!failed || answer.contains("messages"), "{answer}");
    if status == Status::OK {
        assert!(answer.contains(r#""model":"routed""#), "{answer}");
    }
    assert!(!answer.contains("failure hook broke"));
    assert_eq!(hook.failures.load(Ordering::SeqCst), usize::from(failed));
    let calls = test.sent.lock().unwrap();
    assert_eq!(calls.len(), usize::from(!matches!(script, Script::Refuse)));
    if matches!(script, Script::Rename) {
        assert!(calls[0].contains("renamed"));
        assert!(!calls[0].contains("original"));
    }
}

#[tokio::test]
async fn messages_http_search() {
    let test = fixture(Status::OK).await;
    install_entry(&test.state, false);
    let ask = r#"{"model":"messages","stream":true,"max_tokens":12,"tools":[{"name":"search","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"start"}]}"#;
    let reply = test.post("/v1/messages", ask, Status::OK).await;
    assert!(
        reply.contains("message_start") && reply.contains("hooked"),
        "{reply}"
    );
    assert!(test.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn empty_chat_preserves_the_tool() {
    let test = fixture(Status::OK).await;
    assert!(test.post(PATH, ASK, Status::OK).await.contains("first"));
    let calls = test.sent.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("original"));
}

pub(super) struct Probe {
    pub(super) gates: AtomicUsize,
    depths: Mutex<Vec<Option<Json>>>,
    successes: AtomicUsize,
    remove: Option<Slot>,
    mode: Mode,
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Messages,
    Follow,
    Skip,
    Stream,
    Ceiling,
    Repeated,
}

impl CallbackLogger for Probe {
    fn callback_name(&self) -> &'static str {
        "probe"
    }
}

#[async_trait]
impl DeploymentHook for Probe {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        assert!(matches!(call_type, Some(CallType::Acompletion)));
        let depth = "_agentic_loop_depth";
        let current = request.get(depth).cloned();
        if current.is_none() {
            assert_eq!(request.get("model"), Some(&json(r#""openai/gpt-4o-mini""#)));
        }
        self.depths.lock().unwrap().push(current);
        let mut modified = request.clone();
        modified.insert("temperature".to_owned(), Json::Null);
        modified.shift_remove("model_info");
        let marker = "_code_interpreter_interception_converted_stream";
        let (key, value) = match self.mode {
            Mode::Stream => {
                modified.insert("stream".to_owned(), Json::Bool(false));
                (marker, Json::Bool(true))
            }
            Mode::Ceiling => (depth, json("3")),
            Mode::Repeated => ("_agentic_loop_fingerprints", json(r#"["{}"]"#)),
            Mode::Skip | Mode::Follow | Mode::Messages => return Ok(Some(modified)),
        };
        modified.insert(key.to_owned(), value);
        Ok(Some(modified))
    }

    async fn success_deployment_hook(
        &self,
        _request: &RequestMap,
        response: &Json,
        call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        assert!(matches!(call_type, Some(CallType::Acompletion)));
        if matches!(self.mode, Mode::Follow) {
            assert!(serde_json::to_string(response).unwrap().contains("second"));
        }
        self.successes.fetch_add(1, Ordering::SeqCst);
        if matches!(self.mode, Mode::Stream) {
            assert!(serde_json::to_string(response).unwrap().contains("first"));
            return Ok(Some(json(NEXT)));
        }
        Ok(None)
    }
}

#[async_trait]
impl AgenticCallback for Probe {
    fn callback_name(&self) -> &'static str {
        "probe"
    }

    fn overrides(&self) -> AgenticOverrides {
        let active = !matches!(self.mode, Mode::Skip | Mode::Stream);
        AgenticOverrides {
            should_run: active,
            build_plan: active,
            ..AgenticOverrides::default()
        }
    }

    async fn should_run_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        let turn = self.gates.fetch_add(1, Ordering::SeqCst);
        let messages = matches!(self.mode, Mode::Messages);
        let provider = if messages { "anthropic" } else { "openai" };
        assert_eq!(call.custom_llm_provider, provider);
        assert!(!call.stream);
        Ok(AgenticGate {
            run: turn == 0,
            tools: JsonMap::new(),
        })
    }

    async fn build_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        if let Some(slot) = &self.remove {
            assert!(call.logging.unwrap().call_id.is_some());
            assert_eq!(call.optional_params["max_tokens"].get(), "12");
            slot.replace("probe", None).unwrap();
        }
        assert!(
            matches!(self.mode, Mode::Messages)
                || call.optional_params.keys().all(|key| !matches!(
                    key.as_str(),
                    "model"
                        | "messages"
                        | "stream"
                        | "acompletion"
                        | "deployment_id"
                        | "temperature"
                ))
        );
        if matches!(self.mode, Mode::Follow) {
            return Ok(serde_json::from_str(r#"{"run_agentic_loop":true,"request_patch":{"model":"openai/gpt-4o","messages":[{"role":"user","content":"patched"}]}}"#).unwrap());
        }
        Ok(serde_json::from_str(r#"{"run_agentic_loop":true,"request_patch":{"messages":[{"role":"user","content":"patched"}]}}"#).unwrap())
    }
}

pub(super) fn probe(state: &ServerState, mode: Mode) -> Arc<Probe> {
    let callback = Arc::new(Probe {
        gates: AtomicUsize::new(0),
        depths: Mutex::default(),
        successes: AtomicUsize::new(0),
        remove: matches!(mode, Mode::Follow).then(|| state.sdk_callbacks.clone()),
        mode,
    });
    let deployment: Arc<dyn DeploymentHook> = Arc::<Probe>::clone(&callback);
    let entry = SdkCallbackEntry {
        name: "probe".to_owned(),
        agentic: Some(Arc::<Probe>::clone(&callback)),
        deployment: (!matches!(mode, Mode::Messages)).then_some(deployment),
        pre_request: None,
        search: None,
    };
    state.sdk_callbacks.replace("probe", Some(entry)).unwrap();
    let snapshot = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging).unwrap();
    assert!(snapshot.configured_chat);
    callback
}

#[tokio::test]
async fn chat_patches_the_followup() {
    let test = fixture(Status::OK).await;
    let hook = probe(&test.state, Mode::Follow);
    let answer = test.post(PATH, ASK, Status::OK).await;
    assert!(answer.contains("second"), "{answer}");
    assert_eq!(*hook.depths.lock().unwrap(), [None, Some(json("1"))]);
    assert_eq!(hook.gates.load(Ordering::SeqCst), 2);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 2);
    let sent = test.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("patched"));
    assert!(sent[1].contains(r#""model":"gpt-4o""#), "{}", sent[1]);
    assert!(!sent[1].contains(r#""content":"start""#));
}

#[tokio::test]
async fn chat_router_skips_inert_gate() {
    let test = fixture(Status::OK).await;
    let router = router_completion(&test.state).unwrap().completion;
    let hook = probe(&test.state, Mode::Skip);
    let request = serde_json::from_str(ASK).unwrap();
    let answer = router
        .acompletion(request, Some(&logging(0.0_f64)), None)
        .await
        .unwrap();
    assert!(matches!(answer, AsyncAnswer::Response(_)));
    assert_eq!(hook.gates.load(Ordering::SeqCst), 0);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 1);
    drain_tasks(&test.state).await;
}

#[tokio::test]
async fn stream_restores_chat_events() {
    let test = fixture(Status::OK).await;
    let hook = probe(&test.state, Mode::Stream);
    let ask = ASK.replace(r#""model""#, r#""stream":true,"model""#);
    let body = test.post(PATH, &ask, Status::OK).await;
    assert!(body.contains("second"), "{body}");
    assert!(body.contains("https://example.org/cite"), "{body}");
    assert_eq!(hook.successes.load(Ordering::SeqCst), 1);
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    assert_eq!(hook.gates.load(Ordering::SeqCst), 0);
    let calls = test.sent.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].contains(r#""stream":true"#));
}

#[rstest]
#[case::depth(Mode::Ceiling, "max_agentic_loops")]
#[case::fingerprint(Mode::Repeated, "fingerprint")]
#[tokio::test]
async fn chat_loop_safety_errors(#[case] mode: Mode, #[case] message: &str) {
    let test = fixture(Status::OK).await;
    let hook = probe(&test.state, mode);
    let reply = test.post(PATH, ASK, REFUSED).await;
    assert!(reply.contains(message), "{reply}");
    assert_eq!(hook.gates.load(Ordering::SeqCst), 1);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn messages_direct_followup() {
    let test = fixture(Status::OK).await;
    let callback = probe(&test.state, Mode::Messages);
    let ask = format!(
        r#"{{"model":"anthropic/claude-3-haiku-20240307","api_base":"http://{}","api_key":"sk-test","messages":[{{"role":"user","content":"start"}}],"max_tokens":12}}"#,
        test.address
    );
    let parts = MessagesCallParts {
        dispatch: Arc::new(messages_dispatch(&test.state)),
        routing: None,
        read_through: None,
        mock: test.state.config.sections.mock_testing_params,
        user_model: None,
    };
    let steps = MessagesCallSteps::new("anthropic_messages", parts);
    let result = steps
        .call(serde_json::from_str(&ask).unwrap(), false, None)
        .await;
    assert_eq!(answer_text(result), "hooked");
    drain_tasks(&test.state).await;
    assert_eq!(callback.gates.load(Ordering::SeqCst), 2);
    let sent = test.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("patched"));
}
