use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode as Status, Uri, header::CONTENT_TYPE};
use axum::{Router, body::to_bytes, routing::post};
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap};
use betterlite_core::api::skills::wiring::request::SKILLS_STATE_KEY;
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::{reply::reply as fixture_reply, server::serve};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, Guardrail, HookError};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use futures_util::StreamExt as _;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{
    HOOKED, MESSAGE, MessagesExecuteError, MessagesOutcome, PreRequestHook, RENAMED_TOOLS, Script,
    SdkHooks, answer_text, install, install_entry, json, messages_dispatch, upstream,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::sdk_hooks::continuation::Direct;
use crate::app::inference::sdk_hooks::{selected::select, skills::SkillsDeployment};
use crate::app::inference::success_logging::SuccessExit;
use crate::cache_settings_update::manager::CacheParams;
use crate::failure_hook::ports::RequestStatus;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::routes::chat::{PreparedChat, Stepped};
use crate::routes::tests::xai_failure::{hooked, step_state};
use crate::state::ServerState;
use crate::state::sdk_callbacks::{Slot, list::SdkCallbackEntry};

const PATH: &str = "/v1/chat/completions";
const ASK: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tools":[{"type":"function","function":{"name":"original","parameters":{"type":"object"}}}],"max_tokens":12}"#;
const FIRST: &str = r#"{"id":"c1","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"}]}"#;
pub(super) const NEXT: &str = r#"{"id":"c2","object":"chat.completion","created":2,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"second","annotations":[{"type":"url_citation","url_citation":{"url":"https://example.org/cite"}}]},"finish_reason":"stop"}]}"#;
const SKILL_STATE: &str =
    r#"{"_litellm_code_execution_enabled":true,"_skill_files":{"example":{"README.md":"aGk="}}}"#;
const TOOL: &str = r#"{"id":"c3","object":"chat.completion","created":3,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_skill","type":"function","function":{"name":"litellm_code_execution","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
const ERROR: &str = r#"{"error":{"message":"bad tool","type":"invalid_request_error","param":"messages","code":null}}"#;

struct Fixture {
    app: Router,
    state: Arc<ServerState>,
    sent: Arc<Mutex<Vec<String>>>,
    address: SocketAddr,
    tracking: TestProxyLogging,
    _tasks: JoinSet<()>,
}

async fn fixture(status: Status) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let provider = Router::new().fallback(post(move |uri: Uri, body: String| async move {
        let mut calls = recorded.lock().unwrap();
        let skill = body.contains("skill request");
        calls.push(body);
        let answer = match (status, calls.len()) {
            (Status::OK, 1) if uri.path() == "/v1/messages" => MESSAGE,
            (Status::OK, _) if uri.path() == "/v1/messages" => HOOKED,
            (Status::OK, 1) if skill => TOOL,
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
        "      max_agentic_loops: 1\n  - model_name: messages\n    litellm_params:\n      model: anthropic/claude-sonnet-4-20250514\n      api_key: sk-test\n      api_base: http://{address}\nrouter_settings:\n  num_retries: 0\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n"
    );
    let (app, state, tracking) = hooked_app("openai/gpt-4o-mini", address, &extra).await;
    Fixture {
        app,
        state,
        sent,
        address,
        tracking,
        _tasks: tasks,
    }
}

impl Fixture {
    async fn post(&self, path: &str, body: &str, status: Status) -> String {
        let answer = self.read(path, body, status).await;
        drain_tasks(&self.state).await;
        answer
    }

    async fn read(&self, path: &str, body: &str, status: Status) -> String {
        let response = self.app.clone().oneshot(posted(path, body)).await.unwrap();
        let actual = response.status();
        let mime = response.headers()[CONTENT_TYPE].clone();
        let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let answer = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(actual, status, "{answer}");
        if answer.contains("[DONE]") {
            assert!(mime.to_str().unwrap().starts_with("text/event-stream"));
        }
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
    if failed {
        assert!(
            answer.contains("messages") && answer.contains("invalid_request_error"),
            "{answer}"
        );
    }
    if status == Status::OK {
        assert!(answer.contains(r#""model":"routed""#), "{answer}");
    }
    assert!(!answer.contains("failure hook broke"));
    assert_eq!(hook.failures.lock().unwrap().len(), usize::from(failed));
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
    logging: OnceLock<Arc<Mutex<LoggingState>>>,
    depths: Mutex<Vec<Option<Json>>>,
    successes: AtomicUsize,
    remove: Option<Slot>,
    mode: Mode,
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Messages,
    Skills,
    Follow,
    Skip,
    Stream,
    Ceiling,
    Repeated,
    Limit,
    Reject,
}

impl CallbackLogger for Probe {
    fn callback_name(&self) -> &'static str {
        "probe"
    }
}

#[async_trait]
impl DeploymentHook for Probe {
    fn guardrail(&self) -> Option<Guardrail> {
        matches!(self.mode, Mode::Reject).then(|| Guardrail {
            name: Some("review".to_owned()),
            default_on: true,
        })
    }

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
                if request.get("stream") != Some(&Json::Bool(true)) {
                    return Ok(Some(modified));
                }
                modified.insert("stream".to_owned(), Json::Bool(false));
                (marker, Json::Bool(true))
            }
            Mode::Skills => (SKILLS_STATE_KEY, json(SKILL_STATE)),
            Mode::Ceiling => (depth, json("3")),
            Mode::Repeated => ("_agentic_loop_fingerprints", json(r#"["{}"]"#)),
            Mode::Skip | Mode::Follow | Mode::Limit | Mode::Reject | Mode::Messages => {
                return Ok(Some(modified));
            }
        };
        modified.insert(key.to_owned(), value);
        Ok(Some(modified))
    }

    async fn success_deployment_hook(
        &self,
        request: &RequestMap,
        response: &Json,
        call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        assert!(matches!(call_type, Some(CallType::Acompletion)));
        if matches!(self.mode, Mode::Follow) {
            assert!(serde_json::to_string(response).unwrap().contains("second"));
        }
        if matches!(self.mode, Mode::Reject) {
            return Err(HookError::Failed {
                hook: "review".to_owned(),
                message: "rejected answer".to_owned(),
            });
        }
        if matches!(self.mode, Mode::Skills) {
            self.remove
                .as_ref()
                .unwrap()
                .replace("probe", None)
                .unwrap();
        }
        if let Some(state) = self.logging.get() {
            assert_eq!(state.lock().unwrap().stream, Some(true));
        }
        self.successes.fetch_add(1, Ordering::SeqCst);
        if matches!(self.mode, Mode::Stream)
            && request.contains_key("_code_interpreter_interception_converted_stream")
        {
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
        let active = !matches!(
            self.mode,
            Mode::Skip | Mode::Stream | Mode::Skills | Mode::Reject
        );
        AgenticOverrides {
            should_run: active,
            run_loop: false,
            build_plan: active,
            post_response: false,
            cleanup: false,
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
        let limit = matches!(self.mode, Mode::Limit);
        let mut tools = JsonMap::new();
        if limit {
            tools.insert(format!("call_{turn}"), serde_json::from_str("{}").unwrap());
        }
        Ok(AgenticGate {
            run: turn == 0 || limit,
            tools,
        })
    }

    async fn build_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        if let Some(slot) = &self.remove {
            if matches!(self.mode, Mode::Follow) {
                assert!(call.logging.unwrap().call_id.is_some());
                assert_eq!(call.optional_params["max_tokens"].get(), "12");
            }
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
        logging: OnceLock::new(),
        depths: Mutex::default(),
        successes: AtomicUsize::new(0),
        remove: matches!(mode, Mode::Follow | Mode::Messages | Mode::Skills)
            .then(|| state.sdk_callbacks.clone()),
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
#[case::guardrail(Mode::Reject, "rejected answer")]
#[case::fingerprint(Mode::Repeated, "fingerprint")]
#[tokio::test]
async fn chat_loop_safety_errors(#[case] mode: Mode, #[case] message: &str) {
    let test = fixture(Status::OK).await;
    let hook = probe(&test.state, mode);
    let reply = test.post(PATH, ASK, REFUSED).await;
    assert!(reply.contains(message), "{reply}");
    let turns = usize::from(!matches!(mode, Mode::Reject));
    assert_eq!(hook.gates.load(Ordering::SeqCst), turns);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 0);
    assert!(
        !test
            .tracking
            .statuses
            .statuses()
            .iter()
            .any(|entry| entry.1 == RequestStatus::Success)
    );
    let calls = test.sent.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].contains("max_agentic_loops"));
}

#[rstest]
#[case::follow(true)]
#[case::converted(false)]
#[tokio::test]
async fn messages_direct_followup(#[case] follow: bool) {
    let test = fixture(Status::OK).await;
    let callback = follow.then(|| probe(&test.state, Mode::Messages));
    let ask = format!(
        r#"{{"model":"anthropic/claude-3-haiku-20240307","api_base":"http://{}","api_key":"sk-test","messages":[{{"role":"user","content":"start"}}],"max_tokens":12}}"#,
        test.address
    );
    let port = messages_dispatch(&test.state);
    let steps = Direct {
        state: &test.state,
        dispatch: &port,
        logging: None,
    };
    let mut data: Object = serde_json::from_str(&ask).unwrap();
    if !follow {
        data.insert(
            "_websearch_interception_converted_stream".to_owned(),
            JsonValue::Bool(true),
        );
    }
    let result = steps.call(data).await;
    drain_tasks(&test.state).await;
    if let Some(gate) = callback {
        assert_eq!(answer_text(result), "hooked");
        assert_eq!(gate.gates.load(Ordering::SeqCst), 2);
        let sent = test.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("patched"));
    } else {
        assert!(matches!(result.unwrap(), MessagesOutcome::Stream { .. }));
    }
}

#[tokio::test]
async fn chat_skills_followup() {
    let test = fixture(Status::OK).await;
    assert!(test.state.shared.proxy_logging.skills_hook().is_some());
    probe(&test.state, Mode::Skills);
    let request = r#"{"model":"routed","messages":[{"role":"user","content":"skill request"}],"max_tokens":12}"#;
    let answer = test.post(PATH, request, Status::OK).await;
    assert!(
        answer.contains("second") && answer.contains("choices"),
        "{answer}"
    );
    let calls = test.sent.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].contains("_litellm_skills_state"));
    assert!(calls[1].contains("call_skill"), "{}", calls[1]);
}

const OPENING: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"first\"}}]}\n\n";

#[tokio::test]
async fn stream_live_with_callback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, state, _logging) =
        hooked_app("openai/gpt-4o-mini", listener.local_addr().unwrap(), "").await;
    install(&state, Script::Listen);
    let resume = Arc::new(Notify::new());
    let signal = Arc::clone(&resume);
    let upstream = paused(signal);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let body = ASK.replacen('{', r#"{"stream":true,"#, 1);
    let response = timeout(Duration::from_secs(5), app.oneshot(posted(PATH, &body)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), Status::OK);
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "19");
    let mut stream = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8(first.to_vec()).unwrap().contains("first"));
    resume.notify_one();
    let mut tail = String::new();
    while let Some(bytes) = stream.next().await {
        tail.push_str(&String::from_utf8(bytes.unwrap().to_vec()).unwrap());
    }
    assert!(tail.contains("[DONE]"));
    drain_tasks(&state).await;
}

fn paused(signal: Arc<Notify>) -> Router {
    let send = move || async move {
        let chunks = async_stream::stream! {
            yield Ok::<_,Infallible>(OPENING);
            signal.notified().await;
            yield Ok("data: [DONE]\n\n");
        };
        (
            [
                ("content-type", "text/event-stream"),
                ("x-ratelimit-remaining-requests", "19"),
            ],
            Body::from_stream(chunks),
        )
    };
    Router::new().fallback(post(send))
}

#[rstest]
#[case::skip_read(r#""caching":true"#, r#""caching":false"#)]
#[case::no_cache(r#""caching":true"#, r#""caching":true,"cache":{"no-cache":true}"#)]
#[case::no_store(r#""caching":true,"cache":{"no-store":true}"#, r#""caching":true"#)]
#[case::hit(r#""caching":true"#, r#""caching":true"#)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_cache_controls(#[case] initial: &str, #[case] again: &str) {
    let test = fixture(Status::OK).await;
    install(&test.state, Script::Listen);
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    let previous = test
        .state
        .shared
        .cache_reinit
        .init_cache_usage(&params)
        .unwrap();
    assert!(previous.is_none());
    let ask = |flags: &str| ASK.replacen('{', &format!("{{{flags},"), 1);
    let started = test.read(PATH, &ask(initial), Status::OK).await;
    assert!(started.contains("first"));
    test.state.shared.cache_writes.wait_idle().await;
    let reply = test.post(PATH, &ask(again), Status::OK).await;
    let expected = if initial == again { "first" } else { "second" };
    assert!(reply.contains(expected), "{reply}");
}

struct RemoveTool;

impl CallbackLogger for RemoveTool {
    fn callback_name(&self) -> &'static str {
        "remove_tool"
    }
}

#[async_trait]
impl DeploymentHook for RemoveTool {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        _call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        request.insert("model".to_owned(), json(r#""openai/gpt-4o""#));
        let tools = request.shift_remove("tools").unwrap();
        assert!(
            serde_json::to_string(&tools)
                .unwrap()
                .contains("from_deployment")
        );
        Ok(None)
    }
}

#[tokio::test]
async fn chat_removes_configured_tool() {
    let provider = upstream("200 OK", FIRST);
    let extra = "      tools: [{type: function, function: {name: from_deployment, parameters: {type: object}}}]\n";
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, extra).await;
    let entry = SdkCallbackEntry {
        name: "remove_tool".to_owned(),
        deployment: Some(Arc::new(RemoveTool)),
        agentic: None,
        pre_request: None,
        search: None,
    };
    state
        .sdk_callbacks
        .replace("remove_tool", Some(entry))
        .unwrap();
    let body = r#"{"model":"routed","messages":[{"role":"user","content":"start"}]}"#;
    let reply = app.oneshot(posted(PATH, body)).await.unwrap();
    assert_eq!(reply.status(), Status::OK);
    let sent = provider.finish().unwrap();
    assert!(!sent.body.contains("tools"), "{}", sent.body);
    assert!(sent.body.contains(r#""model":"gpt-4o""#), "{}", sent.body);
    drain_tasks(&state).await;
}

fn prepared(server: &Arc<ServerState>) -> PreparedChat {
    let (parts, ()) = Request::new(()).into_parts();
    let step = Stepped {
        sdk: None,
        hooked: hooked(server, CallType::Acompletion, &step_state()),
        exit: SuccessExit::for_server(server).unwrap(),
        failure: Arc::new(FailureExit::for_server(server).unwrap()),
        server: Arc::clone(server),
        parts,
        client_model: Some("routed".to_owned()),
        cache: None,
    };
    PreparedChat {
        request: ChatRequest::parse(ASK.as_bytes()).unwrap(),
        has_content: true,
        stream: None,
        stepped: Some(step),
    }
}

#[tokio::test]
async fn chat_trusted_skill_state() {
    let test = fixture(Status::OK).await;
    let mut row = test.state.executor.deployments[0].clone();
    let mut attempt = prepared(&test.state);
    select(&mut attempt, &mut row).await.unwrap();
    let step = attempt.stepped.as_mut().unwrap();
    assert!(step.sdk.is_none());
    let state: JsonValue = serde_json::from_str(SKILL_STATE).unwrap();
    step.hooked.data.insert(SKILLS_STATE_KEY.to_owned(), state);
    select(&mut attempt, &mut row).await.unwrap();
    let active = attempt.stepped.as_ref().unwrap().sdk.as_ref().unwrap();
    assert_eq!(active.request[SKILLS_STATE_KEY], json(SKILL_STATE));
    assert!(!attempt.request.passthrough.contains_key(SKILLS_STATE_KEY));
    drain_tasks(&test.state).await;
}

#[tokio::test]
async fn stream_logging_follows_hooks() {
    let test = fixture(Status::OK).await;
    let callback = probe(&test.state, Mode::Stream);
    let mut attempt = prepared(&test.state);
    attempt.request.stream = true;
    let mut row = test.state.executor.deployments[0].clone();
    select(&mut attempt, &mut row).await.unwrap();
    let step = attempt.stepped.as_ref().unwrap();
    let sdk = step.sdk.as_ref().unwrap();
    callback
        .logging
        .get_or_init(|| Arc::clone(&step.hooked.logging));
    assert_eq!(step.hooked.logging.lock().unwrap().stream, Some(false));
    let answer = sdk
        .gateway
        .settle(&sdk.request, Ok(CallOutcome::Response(json(FIRST))))
        .await
        .unwrap();
    assert!(answer.is_converted_stream());
    assert_eq!(step.hooked.logging.lock().unwrap().stream, Some(true));
    drain_tasks(&test.state).await;
}

#[rstest]
#[case::messages(CallType::AnthropicMessages, Status::OK)]
#[case::chat_failure(CallType::Acompletion, Status::BAD_REQUEST)]
#[tokio::test]
async fn messages_skills_followup(#[case] kind: CallType, #[case] status: Status) {
    let test = fixture(status).await;
    let deployment = SkillsDeployment {
        hook: test.state.shared.proxy_logging.skills_hook().unwrap(),
    };
    let source = r#"{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"start"}],"max_tokens":12}"#;
    let mut request: RequestMap = serde_json::from_str(source).unwrap();
    request.insert(SKILLS_STATE_KEY.to_owned(), json(SKILL_STATE));
    let tool = if status == Status::OK {
        json(
            r#"{"id":"msg_a","role":"assistant","content":[{"type":"tool_use","id":"skill","name":"litellm_code_execution","input":{}}],"stop_reason":"tool_use"}"#,
        )
    } else {
        json(TOOL)
    };
    let reply = deployment
        .success_deployment_hook(&request, &tool, Some(kind))
        .await
        .unwrap();
    if status == Status::OK {
        let answer = serde_json::to_string(&reply.unwrap()).unwrap();
        assert!(answer.contains("first"), "{answer}");
        assert!(!answer.contains("choices"));
    } else {
        assert!(reply.is_none());
    }
    assert_eq!(test.sent.lock().unwrap().len(), 1);
    drain_tasks(&test.state).await;
}

#[rstest]
#[case::success("200 OK", FIRST, Status::OK)]
#[case::failure("400 Bad Request", ERROR, Status::BAD_REQUEST)]
#[tokio::test]
async fn chat_result_headers(#[case] status: &str, #[case] body: &str, #[case] expected: Status) {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "provider-call"),
        ("x-ratelimit-remaining-requests", "17"),
        ("set-cookie", "private"),
    ];
    let server = serve(fixture_reply(status, &headers, body), Duration::ZERO).unwrap();
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", server.address, "").await;
    install(&state, Script::Listen);
    let response = app.oneshot(posted(PATH, ASK)).await.unwrap();
    assert_eq!(response.status(), expected);
    let returned = response.headers();
    assert_eq!(returned["llm_provider-x-request-id"], "provider-call");
    assert_eq!(returned["x-ratelimit-remaining-requests"], "17");
    if expected.is_client_error() {
        assert!(!returned.contains_key("llm_provider-set-cookie"));
    }
    assert!(!returned.contains_key("set-cookie"));
    server.finish().unwrap();
    drain_tasks(&state).await;
}

#[tokio::test]
async fn stream_router_converts_reply() {
    let test = fixture(Status::OK).await;
    let router = router_completion(&test.state).unwrap().completion;
    probe(&test.state, Mode::Stream);
    let request = serde_json::from_str(&ASK.replacen('{', r#"{"stream":true,"#, 1)).unwrap();
    let answer = router
        .acompletion(request, Some(&logging(0.0_f64)), None)
        .await
        .unwrap();
    let AsyncAnswer::Stream(mut result) = answer else {
        panic!("expected stream")
    };
    let mut frames = String::new();
    while let Some(chunk) = result.next_chunk().await.unwrap() {
        frames.push_str(&serde_json::to_string(&chunk).unwrap());
    }
    assert!(
        frames.contains("delta") && frames.contains("second"),
        "{frames}"
    );
    result.close().await;
    drain_tasks(&test.state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_replays_cached_chat() {
    let test = fixture(Status::OK).await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    let previous = test
        .state
        .shared
        .cache_reinit
        .init_cache_usage(&params)
        .unwrap();
    assert!(previous.is_none());
    let hook = probe(&test.state, Mode::Stream);
    let body = ASK.replacen('{', r#"{"caching":true,"#, 1);
    let first = test.read(PATH, &body, Status::OK).await;
    assert!(first.contains("first"));
    test.state.shared.cache_writes.wait_idle().await;
    let ask = body.replacen('{', r#"{"stream":true,"#, 1);
    let reply = test.post(PATH, &ask, Status::OK).await;
    assert!(
        reply.contains("first") && reply.contains("[DONE]"),
        "{reply}"
    );
    assert_eq!(test.sent.lock().unwrap().len(), 1);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chat_raw_versioned_model() {
    let version = "gpt-4o-mini-2024-07-18";
    let provider = upstream("200 OK", &FIRST.replace("gpt-4o-mini", version));
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, "").await;
    install(&state, Script::Listen);
    let body = ASK.replacen(
        '{',
        r#"{"metadata":{"_complexity_router_return_raw_model_name":true},"#,
        1,
    );
    let response = app.oneshot(posted(PATH, &body)).await.unwrap();
    assert_eq!(response.status(), Status::OK);
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let answer: Object = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["model"], version);
    provider.finish().unwrap();
    drain_tasks(&state).await;
}

#[tokio::test]
async fn chat_failure_has_rate_limit() {
    let test = fixture(Status::TOO_MANY_REQUESTS).await;
    let hook = install(&test.state, Script::Listen);
    let reply = test.post(PATH, ASK, Status::TOO_MANY_REQUESTS).await;
    assert!(reply.contains("bad tool"));
    let failures = hook.failures.lock().unwrap();
    let [ErrorClass::RateLimit(limit)] = failures.as_slice() else {
        panic!("expected exactly one rate-limit failure, got {failures:?}");
    };
    assert_eq!(limit.context.body_param.as_deref(), Some("messages"));
    assert_eq!(
        limit.context.body_type.as_deref(),
        Some("invalid_request_error")
    );
}

struct ConvertMessages;
#[async_trait]
impl PreRequestHook for ConvertMessages {
    fn callback_name(&self) -> &str {
        "convert"
    }
    async fn pre_request(
        &self,
        _model: &str,
        _messages: &[Json],
        args: &mut RequestMap,
    ) -> Result<Option<RequestMap>, MessagesExecuteError> {
        if args.get("stream") == Some(&Json::Bool(true)) {
            args.insert("stream".to_owned(), Json::Bool(false));
            args.insert(
                "_websearch_interception_converted_stream".to_owned(),
                Json::Bool(true),
            );
            args.insert("tools".to_owned(), json(RENAMED_TOOLS));
        }
        Ok(None)
    }
}

#[rstest]
#[case::converted(false)]
#[case::search(true)]
#[tokio::test]
async fn messages_direct_entry(#[case] search: bool) {
    let test = fixture(Status::OK).await;
    let gate = probe(&test.state, Mode::Messages);
    if search {
        install_entry(&test.state, false);
    } else {
        let entry = SdkCallbackEntry {
            name: "convert".to_owned(),
            pre_request: Some(Arc::new(ConvertMessages)),
            agentic: None,
            search: None,
            deployment: None,
        };
        test.state
            .sdk_callbacks
            .replace("convert", Some(entry))
            .unwrap();
    }
    let mut data = super::request(&format!("http://{}", test.address));
    data.insert("stream".to_owned(), JsonValue::Bool(!search));
    let body = serde_json::to_string(&data).unwrap();
    let reply = test.post("/v1/messages", &body, Status::OK).await;
    assert!(reply.contains("hooked"), "{reply}");
    let sent = test.sent.lock().unwrap();
    if search {
        assert!(sent.is_empty());
        assert_eq!(gate.gates.load(Ordering::SeqCst), 0);
    } else {
        assert!(reply.contains("message_stop"), "{reply}");
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("renamed"));
        assert!(
            sent[1].contains("patched") && sent[1].contains("renamed"),
            "{}",
            sent[1]
        );
    }
}

#[tokio::test]
async fn chat_deployment_limit() {
    let test = fixture(Status::OK).await;
    let hook = probe(&test.state, Mode::Limit);
    let answer = test.post(PATH, ASK, Status::OK).await;
    // The failed nested call is a callback failure at the outer level, so B8294 keeps the first result.
    assert!(answer.contains("first"), "{answer}");
    assert_eq!(hook.gates.load(Ordering::SeqCst), 2);
    let calls = test.sent.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].contains("max_agentic_loops"));
    assert!(!calls[1].contains("max_agentic_loops"));
}
