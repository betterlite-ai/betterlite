#![cfg(test)]

use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode as Status;
use axum::http::header::CONTENT_TYPE;
use axum::{Router, body::to_bytes, routing::post};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopRequestPatch, FollowupMessage, JsonMap};
use betterlite_core::api::chat_agentic_loop::{
    ChatContinuation, ChatLoopCall, ChatLoopResult, LoggingHandle,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::Provider as Adapter;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_websearch::tools::openai_web_search_tool;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::value::RawValue;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::error::ProviderStepError;
use super::{provider_inputs, run_provider_hooks};
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::state::ServerState;
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

const PATH: &str = "/v1/chat/completions";
const ASK: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tools":[{"type":"function","function":{"name":"litellm_web_search","parameters":{"type":"object"}}}]}"#;
const WEB_SEARCH: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tools":[{"type":"web_search_20250305","name":"web_search"}]}"#;
const RESULTS: &str = r#"{"id":"perplexity-ws","results":[{"title":"Paris weather","url":"https://weather.example.test/paris","snippet":"Sunny in Paris.","date":"2025-01-11","last_updated":"2025-01-12"}]}"#;
const FORCED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tool_choice":"required","tools":[{"type":"function","function":{"name":"litellm_web_search","parameters":{"type":"object"}}}]}"#;
const SEARCH: &str = r#"{"id":"c1","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"litellm_web_search","arguments":"{\"query\":\"paris\"}"}}]},"finish_reason":"tool_calls"}]}"#;
const ANSWER: &str = r#"{"id":"c2","object":"chat.completion","created":2,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"sunny"},"finish_reason":"stop"}]}"#;
const CEILING: &str = "      max_agentic_loops: 1\n";
const DROP_TOOLS: &str = "      additional_drop_params: [tools]\n";
const DROP_DESCRIPTION: &str = r#"      additional_drop_params: ["tools[0].function.description"]
"#;
const DROP_VENDOR_FLAG: &str = "      additional_drop_params: [vendor_flag]
      extra_body: {vendor_flag: true, keep: 1}
";
const SEARCH_SETTINGS: &str = "litellm_settings:
  callbacks: [websearch_interception]
  websearch_interception_params:
    enabled_providers: [openai]
    search_tool_name: local-search
";
const MOCKED: &str = r#"      mock_response: {"id": "m1", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini", "choices": [{"index": 0, "message": {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "litellm_web_search", "arguments": "{\"query\":\"paris\"}"}}]}, "finish_reason": "tool_calls"}]}
"#;

#[derive(Clone, Copy)]
enum Run {
    Patch,
    Forward,
    Nothing,
}

struct Rerun {
    run: Run,
    // the request tools each provider gate saw, one entry per call
    gate_tools: Mutex<Vec<usize>>,
    runs: Mutex<Vec<JsonMap>>,
    loop_gates: Mutex<Vec<Box<RawValue>>>,
}

#[derive(Clone, Copy)]
enum Gate {
    Main,
    Chat,
}

impl Rerun {
    // the chat gate asks for a run on a search call; B8294's gate only records what it saw
    fn answer(&self, call: &AgenticCall<'_>, gate: Gate) -> AgenticGate {
        match gate {
            Gate::Main => {
                self.loop_gates
                    .lock()
                    .unwrap()
                    .push(call.response.to_owned());
                AgenticGate::default()
            }
            Gate::Chat => {
                let seen = call.tools.map_or(0, <[_]>::len);
                self.gate_tools.lock().unwrap().push(seen);
                assert!(!call.stream);
                assert_eq!(call.custom_llm_provider, "openai");
                AgenticGate {
                    run: call.response.get().contains("tool_calls"),
                    tools: serde_json::from_str(r#"{"query":"paris"}"#).unwrap(),
                }
            }
        }
    }
}

#[async_trait]
impl AgenticCallback for Rerun {
    fn callback_name(&self) -> &'static str {
        "rerun"
    }

    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: false,
            post_response: false,
            cleanup: false,
        }
    }

    async fn should_run_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        Ok(self.answer(call, Gate::Main))
    }

    async fn should_run_chat_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        Ok(self.answer(call, Gate::Chat))
    }

    async fn run_chat_agentic_loop(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<Option<AgenticLoopRequestPatch>, AgenticHookError> {
        assert_eq!(call.tools["query"].get(), r#""paris""#);
        self.runs.lock().unwrap().push(call.kwargs.clone());
        Ok(match self.run {
            Run::Patch => Some(serde_json::from_str(r#"{"messages":[{"role":"user","content":"patched"}],"optional_params":{"max_tokens":7}}"#).unwrap()),
            // the shape B4119's build_chat_rerun gives: the request's params without tool_choice, and the hook kwargs
            Run::Forward => {
                let mut params = call.optional_params.clone();
                params.shift_remove("tool_choice");
                let mut kwargs = call.kwargs.clone();
                kwargs.shift_remove("custom_llm_provider");
                Some(AgenticLoopRequestPatch {
                    model: None,
                    messages: Some(serde_json::from_str(r#"[{"role":"user","content":"patched"}]"#).unwrap()),
                    tools: None,
                    max_tokens: None,
                    optional_params: params,
                    kwargs,
                })
            }
            Run::Nothing => None,
        })
    }
}

struct Upstream {
    sent: Arc<Mutex<Vec<String>>>,
    address: SocketAddr,
    _tasks: JoinSet<()>,
}

async fn upstream(answers: &'static [&'static str]) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let provider = Router::new().fallback(post(move |body: String| async move {
        let mut calls = recorded.lock().unwrap();
        let answer = answers.get(calls.len()).copied().unwrap_or(ANSWER);
        calls.push(body);
        ([(CONTENT_TYPE, "application/json")], answer)
    }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    Upstream {
        sent,
        address,
        _tasks: tasks,
    }
}

fn install(state: &ServerState, run: Run) -> Arc<Rerun> {
    let callback = Arc::new(Rerun {
        run,
        gate_tools: Mutex::default(),
        runs: Mutex::default(),
        loop_gates: Mutex::default(),
    });
    let entry = SdkCallbackEntry {
        name: "rerun".to_owned(),
        deployment: None,
        agentic: Some(Arc::<Rerun>::clone(&callback)),
        pre_request: None,
        search: None,
    };
    state.sdk_callbacks.replace("rerun", Some(entry)).unwrap();
    callback
}

async fn chat(
    ask: &str,
    answers: &'static [&'static str],
    extra: &str,
    run: Option<Run>,
) -> (String, Vec<String>, Option<Arc<Rerun>>) {
    let provider = upstream(answers).await;
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, extra).await;
    let callback = run.map(|mode| install(&state, mode));
    let answer = post_chat(app, &state, ask).await;
    let sent = provider.sent.lock().unwrap().clone();
    (answer, sent, callback)
}

async fn post_chat(app: Router, state: &ServerState, ask: &str) -> String {
    let response = app.oneshot(posted(PATH, ask)).await.unwrap();
    assert_eq!(response.status(), Status::OK);
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    drain_tasks(state).await;
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn openai_run_patch_sends_the_followup_before_the_main_loop() {
    let (answer, sent, callback) = chat(ASK, &[SEARCH, ANSWER], "", Some(Run::Patch)).await;
    assert!(answer.contains("sunny"), "{answer}");
    assert_eq!(sent.len(), 2);
    assert!(sent[0].contains("start"));
    assert!(
        sent[1].contains("patched") && !sent[1].contains("start"),
        "{}",
        sent[1]
    );
    assert!(sent[1].contains(r#""max_tokens":7"#), "{}", sent[1]);
    let hook = callback.unwrap();
    // the patched follow-up carries no tools, so its own provider gate sees none
    assert_eq!(*hook.gate_tools.lock().unwrap(), [1, 0]);
    let runs = hook.runs.lock().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["custom_llm_provider"].get(), r#""openai""#);
    let loop_gates = hook.loop_gates.lock().unwrap();
    assert_eq!(loop_gates.len(), 2);
    assert!(loop_gates.iter().all(|seen| seen.get().contains("sunny")));
}

#[tokio::test]
async fn openai_followup_has_no_ceiling() {
    let (answer, sent, callback) =
        chat(ASK, &[SEARCH, SEARCH, ANSWER], CEILING, Some(Run::Patch)).await;
    assert!(answer.contains("sunny"), "{answer}");
    assert_eq!(sent.len(), 3);
    let hook = callback.unwrap();
    assert_eq!(*hook.gate_tools.lock().unwrap(), [1, 0, 0]);
    let runs = hook.runs.lock().unwrap();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .all(|kwargs| !kwargs.contains_key("_agentic_loop_depth"))
    );
    assert!(
        sent.iter()
            .all(|body| !body.contains("_agentic_loop_depth"))
    );
}

#[tokio::test]
async fn run_none_leaves_one_upstream_call() {
    let (answer, sent, callback) = chat(ASK, &[SEARCH, ANSWER], "", Some(Run::Nothing)).await;
    assert!(answer.contains("litellm_web_search"), "{answer}");
    assert_eq!(sent.len(), 1);
    let hook = callback.unwrap();
    assert_eq!(*hook.gate_tools.lock().unwrap(), [1]);
    assert_eq!(hook.runs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn empty_callbacks_send_the_request_once_unchanged() {
    let (answer, sent, _callback) = chat(ASK, &[SEARCH, ANSWER], "", None).await;
    assert!(answer.contains("litellm_web_search"), "{answer}");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains(r#""content":"start""#), "{}", sent[0]);
    assert!(sent[0].contains("litellm_web_search"), "{}", sent[0]);
    assert!(!sent[0].contains("max_tokens"), "{}", sent[0]);
}

#[tokio::test]
async fn openai_followup_drops_the_tool_choice_the_patch_left_out() {
    let (answer, sent, callback) = chat(FORCED, &[SEARCH, ANSWER], "", Some(Run::Forward)).await;
    assert!(answer.contains("sunny"), "{answer}");
    assert_eq!(sent.len(), 2);
    assert!(
        sent[0].contains(r#""tool_choice":"required""#),
        "{}",
        sent[0]
    );
    assert!(sent[1].contains("patched"), "{}", sent[1]);
    assert!(sent[1].contains("litellm_web_search"), "{}", sent[1]);
    assert!(!sent[1].contains("tool_choice"), "{}", sent[1]);
    let hook = callback.unwrap();
    assert_eq!(*hook.gate_tools.lock().unwrap(), [1, 1]);
    let runs = hook.runs.lock().unwrap();
    assert_eq!(runs.len(), 1);
    // the provider's litellm_params never hold a request param, so the rerun copies no tool_choice back
    assert!(!runs[0].contains_key("tool_choice"));
    assert!(!runs[0].contains_key("tools"));
}

#[tokio::test]
async fn openai_mock_answers_skip_the_provider_hooks() {
    let (answer, sent, callback) = chat(ASK, &[], MOCKED, Some(Run::Nothing)).await;
    assert!(answer.contains("litellm_web_search"), "{answer}");
    assert!(sent.is_empty());
    let hook = callback.unwrap();
    assert!(hook.gate_tools.lock().unwrap().is_empty());
    assert!(hook.runs.lock().unwrap().is_empty());
    let loop_gates = hook.loop_gates.lock().unwrap();
    assert_eq!(loop_gates.len(), 1);
    assert!(loop_gates[0].get().contains("litellm_web_search"));
}

#[tokio::test]
async fn openai_dropped_tools_never_reach_the_provider_gate() {
    let (_answer, sent, callback) =
        chat(ASK, &[SEARCH, ANSWER], DROP_TOOLS, Some(Run::Nothing)).await;
    assert_eq!(sent.len(), 1);
    let hook = callback.unwrap();
    assert_eq!(*hook.gate_tools.lock().unwrap(), [0]);
    let runs = hook.runs.lock().unwrap();
    assert!(!runs[0].contains_key("tools"));
    assert!(!runs[0].contains_key("additional_drop_params"));
}

// The in-memory gateway skips the binary's startup step that loads the router's search tools.
fn install_search(state: &ServerState, address: SocketAddr) {
    let handle = &state.shared.router;
    if handle.get().is_none() {
        assert!(
            handle
                .install_from_config(&state.config, false, RouterConstruction::default())
                .unwrap()
        );
    }
    let router = handle.get().unwrap();
    router.search_tools.replace(vec![SearchToolEntry {
        search_tool_id: None,
        search_tool_name: Some("local-search".to_owned()),
        litellm_params: SearchToolParams {
            search_provider: Some("perplexity".to_owned()),
            api_key: Some(SecretString::from("sk-search")),
            api_base: Some(format!("http://{address}")),
            extra: IndexMap::new(),
        },
        search_tool_info: None,
    }]);
}

async fn web_search_requests(deployment: &str) -> (ChatRequest, ChatRequest) {
    let provider = upstream(&[SEARCH, ANSWER]).await;
    let search = upstream(&[RESULTS]).await;
    let extra = format!("{deployment}{SEARCH_SETTINGS}");
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, &extra).await;
    install_search(&state, search.address);
    let answer = post_chat(app, &state, WEB_SEARCH).await;
    assert!(answer.contains("sunny"), "{answer}");
    assert_eq!(search.sent.lock().unwrap().len(), 1);
    let sent = provider.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let first = serde_json::from_str(&sent[0]).unwrap();
    let followup = serde_json::from_str(&sent[1]).unwrap();
    (first, followup)
}

#[tokio::test]
async fn openai_search_omits_dropped_extra_body_fields_from_both_requests() {
    let (first, followup) = web_search_requests(DROP_VENDOR_FLAG).await;
    assert_eq!(first.passthrough["keep"], 1_u64);
    assert!(!first.passthrough.contains_key("vendor_flag"));
    assert!(!first.passthrough.contains_key("extra_body"));
    assert_eq!(followup.passthrough["keep"], 1_u64);
    assert!(!followup.passthrough.contains_key("vendor_flag"));
    assert!(!followup.passthrough.contains_key("extra_body"));
}

#[tokio::test]
async fn openai_search_restores_the_dropped_description_on_the_followup() {
    let (first, followup) = web_search_requests(DROP_DESCRIPTION).await;
    let mut tools = followup.tools.unwrap();
    assert_eq!(
        serde_json::to_value(&tools).unwrap(),
        serde_json::to_value([openai_web_search_tool()]).unwrap()
    );
    tools[0].function.as_mut().unwrap().description = None;
    assert_eq!(first.tools.unwrap(), tools);
}

const SEARCH_OPTIONS: &str = r#"{
    "metadata":{"user_api_key_auth":{"team_id":"blue"}},
    "litellm_metadata":{"session_id":"abc"},
    "litellm_params":{"litellm_session_id":"xyz"},
    "_litellm_internal":true,
    "_betterlite_startup_index":0,
    "litellm_trace_id":"trace",
    "max_agentic_loops":1,
    "drop_params":false,
    "additional_drop_params":["tools[0].function.strict"],
    "allowed_openai_params":["temperature"],
    "tools":[{"type":"function","function":{"name":"lookup","strict":true}}],
    "temperature":0.2
}"#;

#[test]
fn openai_search_receives_caller_metadata_and_only_the_kept_tool_fields() {
    let options: JsonMap = serde_json::from_str(SEARCH_OPTIONS).unwrap();
    let mut request: JsonMap =
        serde_json::from_str(r#"{"model":"routed","messages":[],"stream":false}"#).unwrap();
    request.extend(options.clone());
    let drops = [String::from("tools[0].function.strict")];
    let (params, kwargs) = provider_inputs(&options, &request, &drops).unwrap();
    assert_eq!(params.len(), 3);
    assert_eq!(params["extra_body"].get(), "{}");
    assert_eq!(params["temperature"].get(), "0.2");
    let expected = r#"[{"type":"function","function":{"name":"lookup"}}]"#;
    assert_eq!(
        serde_json::from_str::<Json>(params["tools"].get()).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
    assert_eq!(kwargs.len(), 8);
    assert!(!kwargs.contains_key("additional_drop_params"));
    assert!(!kwargs.contains_key("allowed_openai_params"));
    assert_eq!(kwargs["drop_params"].get(), "false");
    assert_eq!(kwargs["metadata"].get(), request["metadata"].get());
    assert_eq!(kwargs["litellm_metadata"].get(), r#"{"session_id":"abc"}"#);
    assert_eq!(
        kwargs["litellm_params"].get(),
        r#"{"litellm_session_id":"xyz"}"#
    );
    assert_eq!(kwargs["_litellm_internal"].get(), "true");
    assert_eq!(kwargs["_betterlite_startup_index"].get(), "0");
    assert_eq!(kwargs["litellm_trace_id"].get(), r#""trace""#);
    assert_eq!(kwargs["max_agentic_loops"].get(), "1");
}

#[rstest]
#[case::merge_before_drop(
    r#"{"extra_body":{"vendor_flag":false,"model":"other","mode":"old","keep":1},"vendor_flag":true,"mode":"new","temperature":0.2}"#,
    &["vendor_flag"],
    r#"{"extra_body":{"keep":1,"mode":"new"},"temperature":0.2}"#
)]
#[case::drop_after_merge(
    r#"{"extra_body":{"keep":0},"vendor":{"internal":true,"visible":false}}"#,
    &["extra_body.vendor.internal"],
    r#"{"extra_body":{"keep":0,"vendor":{"visible":false}}}"#
)]
#[case::whole_body(
    r#"{"extra_body":{"keep":1},"vendor":true,"max_tokens":5}"#,
    &["extra_body"],
    r#"{"max_tokens":5}"#
)]
#[case::transport_controls(
    r#"{"_skip_mcp_handler":true,"_skip_responses_api_bridge":false,"default_headers":{"x-test":"a"},"vendor":1}"#,
    &[],
    r#"{"extra_body":{"vendor":1}}"#
)]
fn openai_hook_sees_the_merged_extra_body(
    #[case] input: &str,
    #[case] dropped: &[&str],
    #[case] expected: &str,
) {
    let options: JsonMap = serde_json::from_str(input).unwrap();
    let drops: Vec<String> = dropped.iter().map(ToString::to_string).collect();
    let (params, kwargs) = provider_inputs(&options, &options, &drops).unwrap();
    assert!(kwargs.is_empty());
    assert_eq!(
        serde_json::from_str::<Json>(&serde_json::to_string(&params).unwrap()).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[test]
fn openai_null_extra_body_cannot_replace_the_merged_provider_fields() {
    let request = serde_json::from_str(r#"{"extra_body":null,"vendor":0}"#).unwrap();
    let options = serde_json::from_str(r#"{"vendor":0}"#).unwrap();
    let (params, kwargs) = provider_inputs(&options, &request, &[]).unwrap();
    assert!(kwargs.is_empty());
    assert_eq!(params["extra_body"].get(), r#"{"vendor":0}"#);
}

#[test]
fn openai_hook_rejects_an_invalid_extra_body() {
    let options: JsonMap = serde_json::from_str(r#"{"extra_body":[]}"#).unwrap();
    let error = provider_inputs(&options, &options, &[]).unwrap_err();
    assert_eq!(error.to_string(), "extra_body must be an object");
}

#[test]
fn openai_invalid_nested_drop_returns_the_path_error() {
    let options = JsonMap::new();
    let drops = [format!("tools.{}", "x".repeat(512))];
    let result = provider_inputs(&options, &options, &drops);
    assert!(matches!(result, Err(ProviderStepError::DropPath(_))));
}

#[derive(Default)]
struct Recorded {
    models: Mutex<Vec<String>>,
}

#[async_trait]
impl ChatContinuation for Recorded {
    type Error = fmt::Error;

    async fn complete(
        &self,
        model: &str,
        _messages: &[FollowupMessage],
        _params: &JsonMap,
        _kwargs: &JsonMap,
    ) -> Result<ChatLoopResult, fmt::Error> {
        self.models.lock().unwrap().push(model.to_owned());
        Ok(ChatLoopResult::Response(
            RawValue::from_string(ANSWER.to_owned()).unwrap(),
        ))
    }
}

#[rstest]
#[case::openai(Adapter::OpenAi { model: "gpt-4o-mini".to_owned() }, true)]
#[case::other(Adapter::Unsupported { model: "anthropic/claude".to_owned() }, false)]
#[tokio::test]
async fn openai_adapter_alone_runs_the_provider_loop(
    #[case] provider: Adapter,
    #[case] runs: bool,
) {
    let callback = Arc::new(Rerun {
        run: Run::Patch,
        gate_tools: Mutex::default(),
        runs: Mutex::default(),
        loop_gates: Mutex::default(),
    });
    let callbacks: Vec<Arc<dyn AgenticCallback>> = vec![callback];
    let response = RawValue::from_string(SEARCH.to_owned()).unwrap();
    let optional_params: JsonMap = serde_json::from_str(r#"{"tools":[]}"#).unwrap();
    let kwargs = JsonMap::new();
    let call = ChatLoopCall {
        response: &response,
        model: "gpt-4o-mini",
        messages: &[],
        optional_params: &optional_params,
        kwargs: &kwargs,
        logging: LoggingHandle::Absent,
        custom_llm_provider: "openai",
        stream: false,
    };
    let continuation = Recorded::default();
    let result = run_provider_hooks(&call, &provider, &callbacks, &continuation)
        .await
        .unwrap();
    assert_eq!(result.is_some(), runs);
    let expected: &[&str] = if runs { &["gpt-4o-mini"] } else { &[] };
    assert_eq!(*continuation.models.lock().unwrap(), expected);
}
