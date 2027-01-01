#![cfg(test)]

mod inputs;
mod kwargs;

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode as Status, Uri};
use axum::{Router, body::to_bytes, routing::post};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{
    AgenticLoopPlan, AgenticLoopRequestPatch, FollowupMessage, JsonMap,
};
use betterlite_core::api::chat_agentic_loop::{
    ChatContinuation, ChatLoopCall, ChatLoopResult, LoggingHandle,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::Provider as Adapter;
use betterlite_openai::chat::{ChatRequest, MessageContent, Role};
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::completion_call::request::chat_body;
use betterlite_sdk::completion_request::{
    call::PreparedCompletion, error::CompletionRequestError, prepare_acompletion,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;
use betterlite_websearch::tools::openai_web_search_tool;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::value::RawValue;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::error::ProviderStepError;
use super::kwargs::provider_kwargs;
use super::{ProviderAttempt, run_provider_hooks};
use crate::app::inference::completion_target::Client;
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::state::ServerState;
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

const PATH: &str = "/v1/chat/completions";
const ASK: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tools":[{"type":"function","function":{"name":"litellm_web_search","parameters":{"type":"object"}}}]}"#;
const WEB_SEARCH: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tools":[{"type":"web_search_20250305","name":"web_search"}]}"#;
const STREAM_SEARCH: &str = r#"{"model":"routed","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"start"}],"tools":[{"type":"web_search_20250305","name":"web_search"}]}"#;
const PLAN: &str = r#"{"id":"c0","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"needs_plan"},"finish_reason":"stop"}]}"#;
const RESULTS: &str = r#"{"id":"perplexity-ws","results":[{"title":"Paris weather","url":"https://weather.example.test/paris","snippet":"Sunny in Paris.","date":"2025-01-11","last_updated":"2025-01-12"}]}"#;
const FORCED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"tool_choice":"required","tools":[{"type":"function","function":{"name":"litellm_web_search","parameters":{"type":"object"}}}]}"#;
const SEARCH: &str = r#"{"id":"c1","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"litellm_web_search","arguments":"{\"query\":\"paris\"}"}}]},"finish_reason":"tool_calls"}]}"#;
const ANSWER: &str = r#"{"id":"c2","object":"chat.completion","created":2,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"sunny"},"finish_reason":"stop"}]}"#;
const CEILING: &str = "      max_agentic_loops: 1\n";
const DROP_TOOLS: &str = "      additional_drop_params: [tools]\n";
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

#[derive(Clone, Copy, Debug)]
enum Run {
    Patch,
    Forward,
    Headers,
    MainPlan,
    Nothing,
}

struct Rerun {
    run: Run,
    // the request tools each provider gate saw, one entry per call
    gate_tools: Mutex<Vec<usize>>,
    gate_kwargs: Mutex<Vec<JsonMap>>,
    params: Mutex<Vec<JsonMap>>,
    runs: Mutex<Vec<JsonMap>>,
    loop_gates: Mutex<Vec<Box<RawValue>>>,
    main_kwargs: Mutex<Vec<JsonMap>>,
}

#[derive(Clone, Copy)]
enum Gate {
    Main,
    Chat,
}

impl Rerun {
    fn answer(&self, call: &AgenticCall<'_>, gate: Gate) -> AgenticGate {
        match gate {
            Gate::Main => {
                self.main_kwargs.lock().unwrap().push(call.kwargs.clone());
                let mut responses = self.loop_gates.lock().unwrap();
                responses.push(call.response.to_owned());
                AgenticGate {
                    run: matches!(self.run, Run::MainPlan) && responses.len() == 1,
                    tools: JsonMap::new(),
                }
            }
            Gate::Chat => {
                let seen = call.tools.map_or(0, <[_]>::len);
                self.gate_tools.lock().unwrap().push(seen);
                self.gate_kwargs.lock().unwrap().push(call.kwargs.clone());
                assert!(!call.stream);
                assert_eq!(call.custom_llm_provider, "openai");
                AgenticGate {
                    run: call.response.get().contains("tool_calls")
                        && !matches!(self.run, Run::MainPlan)
                        && (!matches!(self.run, Run::Forward) || seen > 0),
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
            build_plan: matches!(self.run, Run::MainPlan),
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

    async fn build_agentic_loop_plan(
        &self,
        _call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        Ok(serde_json::from_str(r#"{"run_agentic_loop":true,"request_patch":{"messages":[{"role":"user","content":"after-plan"}]}}"#).unwrap())
    }

    async fn run_chat_agentic_loop(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<Option<AgenticLoopRequestPatch>, AgenticHookError> {
        assert_eq!(call.tools["query"].get(), r#""paris""#);
        self.params
            .lock()
            .unwrap()
            .push(call.optional_params.clone());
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
            Run::Headers => Some(header_patch(call)),
            Run::Nothing | Run::MainPlan => None,
        })
    }
}

fn header_patch(call: &AgenticLoopCall<'_>) -> AgenticLoopRequestPatch {
    let headers: IndexMap<String, String> =
        serde_json::from_str(call.optional_params["extra_headers"].get()).unwrap();
    assert_eq!(headers["x-shared"], "extra");
    assert_eq!(headers["x-base"], "initial");
    assert!(!call.kwargs.contains_key("headers"));
    assert!(!call.kwargs.contains_key("extra_headers"));
    let mut patch: AgenticLoopRequestPatch = serde_json::from_str(
        r#"{"messages":[{"role":"user","content":"patched"}],"optional_params":{"extra_headers":{"x-shared":"replaced"}}}"#,
    ).unwrap();
    patch.kwargs.clone_from(call.kwargs);
    patch
}

struct Upstream {
    sent: Arc<Mutex<Vec<String>>>,
    paths: Arc<Mutex<Vec<String>>>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
    address: SocketAddr,
    _tasks: JoinSet<()>,
}

async fn upstream(answers: &'static [&'static str]) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let headers = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&headers);
    let paths = Arc::new(Mutex::new(Vec::new()));
    let routes = Arc::clone(&paths);
    let provider = Router::new().fallback(post(
        move |uri: Uri, fields: HeaderMap, body: String| async move {
            let mut calls = recorded.lock().unwrap();
            let answer = answers.get(calls.len()).copied().unwrap_or(ANSWER);
            received.lock().unwrap().push(fields);
            routes.lock().unwrap().push(uri.path().to_owned());
            calls.push(body);
            ([(CONTENT_TYPE, "application/json")], answer)
        },
    ));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    Upstream {
        sent,
        paths,
        headers,
        address,
        _tasks: tasks,
    }
}

fn rerun_callback(run: Run) -> (Arc<Rerun>, Arc<dyn AgenticCallback>) {
    let callback = Arc::new(Rerun {
        run,
        gate_tools: Mutex::default(),
        gate_kwargs: Mutex::default(),
        params: Mutex::default(),
        runs: Mutex::default(),
        loop_gates: Mutex::default(),
        main_kwargs: Mutex::default(),
    });
    (Arc::clone(&callback), callback)
}

fn install(state: &ServerState, run: Run) -> Arc<Rerun> {
    let (callback, agentic) = rerun_callback(run);
    let entry = SdkCallbackEntry {
        name: "rerun".to_owned(),
        deployment: None,
        agentic: Some(agentic),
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
            .all(|kwargs| !kwargs.contains_key("_agentic_loop_depth")
                && !kwargs.contains_key("max_agentic_loops")
                && !kwargs.contains_key("_agentic_loop_fingerprints"))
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

#[rstest]
#[case::unsupported("      drop_params: true\n", false)]
#[case::global("litellm_settings:\n  drop_params: true\n", false)]
#[case::allowed("      drop_params: true\n", true)]
#[tokio::test]
async fn openai_search_model_gate_uses_the_prepared_tools(
    #[case] settings: &str,
    #[case] allowed: bool,
) {
    let provider = upstream(&[SEARCH, ANSWER]).await;
    let (app, state, _logging) =
        hooked_app("openai/gpt-5-search-api", provider.address, settings).await;
    let hook = install(&state, Run::Forward);
    let ask = if allowed {
        ASK.replace(
            r#""routed""#,
            r#""routed","allowed_openai_params":["tools"],"max_tokens":64"#,
        )
    } else {
        ASK.to_owned()
    };
    let answer = post_chat(app, &state, &ask).await;
    let calls = provider.sent.lock().unwrap();
    let first: ChatRequest = serde_json::from_str(&calls[0]).unwrap();
    assert_eq!(first.tools.is_some(), allowed);
    assert_eq!(hook.runs.lock().unwrap().len(), usize::from(allowed));
    if allowed {
        let params = hook.params.lock().unwrap();
        assert_eq!(params[0]["max_completion_tokens"].get(), "64");
        assert!(!params[0].contains_key("max_tokens"));
        assert_eq!(*hook.gate_tools.lock().unwrap(), [1, 0]);
        assert_eq!(calls.len(), 2);
        let followup: ChatRequest = serde_json::from_str(&calls[1]).unwrap();
        assert_eq!(first.max_completion_tokens, Some(64));
        assert_eq!(first.max_tokens, None);
        assert_eq!(followup.max_completion_tokens, Some(64));
        assert_eq!(followup.max_tokens, None);
        assert!(calls[1].contains("patched"));
        assert!(answer.contains("sunny"));
    } else {
        assert_eq!(*hook.gate_tools.lock().unwrap(), [0]);
        assert_eq!(calls.len(), 1);
        assert!(answer.contains("litellm_web_search"));
    }
}

#[rstest]
#[case::one(r#"{"custom_llm_provider":"openai","extra_headers":{"x-scope":"yes"}}"#)]
#[case::many(r#"[{"custom_llm_provider":"openai","extra_headers":{"x-scope":"yes"}},{"custom_llm_provider":"azure","extra_headers":{"x-scope":"no"}}]"#)]
#[tokio::test]
async fn openai_scoped_and_affinity_headers_join_the_provider_parameters(#[case] scoped: &str) {
    let input = format!(
        r#"{{"headers":{{"x-scope":"base"}},"provider_specific_header":{scoped},"provider_affinity_header":"x-session","litellm_session_id":"caller"}}"#
    );
    let params = prepared(&input, &[]).await.unwrap();
    let headers: IndexMap<String, String> =
        serde_json::from_str(params["extra_headers"].get()).unwrap();
    assert_eq!(headers["x-scope"], "yes");
    assert_eq!(headers["x-session"], "caller");
}

#[tokio::test]
async fn openai_hook_rejects_an_invalid_affinity_header() {
    let mut request =
        serde_json::from_str(r#"{"provider_affinity_header":"authorization"}"#).unwrap();
    let provider = Adapter::OpenAi {
        model: "gpt-4o-mini".to_owned(),
    };
    let Err(error) = regional_attempt(provider, &mut request).await else {
        panic!("authentication headers cannot carry affinity");
    };
    assert!(error.to_string().contains("provider_affinity_header"));
}

#[tokio::test]
async fn openai_affinity_rejects_control_characters_in_session_id() {
    let extra = r#"      provider_affinity_header: x-session
      session_id: "bad\nsession"
"#;
    let provider = upstream(&[]).await;
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, extra).await;
    install(&state, Run::Nothing);
    let response = app.oneshot(posted(PATH, ASK)).await.unwrap();
    assert_eq!(response.status(), Status::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    drain_tasks(&state).await;
    let body: IndexMap<String, JsonMap> = serde_json::from_slice(&bytes).unwrap();
    let error = &body["error"];
    assert!(error["message"].get().contains("session_id"));
    assert_eq!(error["type"].get(), r#""invalid_request_error""#);
    assert_eq!(error["param"].get(), "null");
    assert_eq!(error["code"].get(), r#""400""#);
    assert!(provider.sent.lock().unwrap().is_empty());
}

#[rstest]
#[case::global("", "fixed")]
#[case::per_call(r#","extra_headers":{"x-other":"present"}"#, "caller")]
#[tokio::test]
async fn openai_affinity_uses_global_headers_only_as_fallback(
    #[case] extra_headers: &str,
    #[case] expected: &str,
) {
    let provider = upstream(&[SEARCH, ANSWER]).await;
    let settings = "      provider_affinity_header: x-session
      session_id: caller
litellm_settings:
  headers: {x-session: fixed}
";
    let base = format!("      api_base: http://{}/v1\n", provider.address);
    let (app, state) =
        inputs::configured_gateway(&format!("{base}{settings}"), inputs::REGIONAL).await;
    let hook = install(&state, Run::Forward);
    let ask = ASK.replace(r#""routed""#, &format!(r#""routed"{extra_headers}"#));
    let answer = post_chat(app, &state, &ask).await;
    assert!(answer.contains("sunny"));
    let params = hook.params.lock().unwrap();
    let headers: IndexMap<String, String> =
        serde_json::from_str(params[0]["extra_headers"].get()).unwrap();
    assert_eq!(headers["x-session"], expected);
    let sent = provider.headers.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["x-session"], expected);
    assert_eq!(sent[1]["x-session"], expected);
}

#[tokio::test]
async fn openai_header_replacement_survives_preserved_kwargs() {
    let provider = upstream(&[SEARCH, ANSWER]).await;
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, "").await;
    let hook = install(&state, Run::Headers);
    let ask = r#"{"model":"routed","messages":[{"role":"user","content":"start"}],"headers":{"x-shared":"base","x-base":"initial"},"extra_headers":{"x-shared":"extra"}}"#;
    let answer = post_chat(app, &state, ask).await;
    assert!(answer.contains("sunny"));
    assert_eq!(hook.runs.lock().unwrap().len(), 1);
    let headers = provider.headers.lock().unwrap();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0]["x-shared"], "extra");
    assert_eq!(headers[0]["x-base"], "initial");
    assert_eq!(headers[1]["x-shared"], "replaced");
    assert!(!headers[1].contains_key("x-base"));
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

async fn web_search_requests(deployment: &str, ask: &str) -> (ChatRequest, ChatRequest) {
    let provider = upstream(&[SEARCH, ANSWER]).await;
    let search = upstream(&[RESULTS]).await;
    let extra = format!("{deployment}{SEARCH_SETTINGS}");
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, &extra).await;
    install_search(&state, search.address);
    let answer = post_chat(app, &state, ask).await;
    assert!(answer.contains("sunny"), "{answer}");
    assert_eq!(answer.contains("[DONE]"), ask == STREAM_SEARCH);
    assert_eq!(search.sent.lock().unwrap().len(), 1);
    let sent = provider.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let first = serde_json::from_str(&sent[0]).unwrap();
    let followup = serde_json::from_str(&sent[1]).unwrap();
    (first, followup)
}

#[tokio::test]
async fn openai_search_keeps_the_injected_system_prompt_once() {
    let (first, followup) =
        web_search_requests("      litellm_system_prompt: Answer briefly.\n", WEB_SEARCH).await;
    assert_eq!(first.messages.len(), 2);
    assert_eq!(first.messages[0].role, Role::System);
    assert_eq!(
        first.messages[0].content,
        Some(MessageContent::Text("Answer briefly.".to_owned()))
    );
    assert_eq!(first.messages[1].role, Role::User);
    assert_eq!(followup.messages.len(), 4);
    assert_eq!(&followup.messages[..2], first.messages.as_slice());
    assert_eq!(followup.messages[2].role, Role::Assistant);
    assert_eq!(followup.messages[3].role, Role::Tool);
}

#[tokio::test]
async fn openai_streamed_search_buffers_both_calls_without_stream_options() {
    let (first, followup) = web_search_requests("", STREAM_SEARCH).await;
    assert!(!first.stream);
    assert!(first.stream_options.is_none());
    assert!(!followup.stream);
    assert!(followup.stream_options.is_none());
    assert_eq!(followup.messages.len(), 3);
}

#[tokio::test]
async fn openai_search_inside_a_main_plan_starts_without_inherited_safety_state() {
    let provider = upstream(&[PLAN, SEARCH, ANSWER]).await;
    let search = upstream(&[RESULTS]).await;
    let extra = format!("{CEILING}{SEARCH_SETTINGS}");
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, &extra).await;
    install_search(&state, search.address);
    let hook = install(&state, Run::MainPlan);
    let answer = post_chat(app, &state, WEB_SEARCH).await;
    assert!(answer.contains("sunny"), "{answer}");
    assert_eq!(search.sent.lock().unwrap().len(), 1);
    let sent = provider.sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert!(sent[1].contains("after-plan"));
    assert!(sent[2].contains("call_1"));
    let gates = hook.main_kwargs.lock().unwrap();
    // The innermost answer reaches the main gate before its parent's provider hook returns.
    assert_eq!(gates.len(), 3);
    assert_eq!(gates[0]["max_agentic_loops"].get(), "1");
    assert!(!gates[1].contains_key("max_agentic_loops"));
    assert!(!gates[1].contains_key("_agentic_loop_depth"));
    assert!(!gates[1].contains_key("_agentic_loop_fingerprints"));
    assert_eq!(gates[2]["_agentic_loop_depth"].get(), "1");
    assert!(gates[2].contains_key("_agentic_loop_fingerprints"));
}

#[tokio::test]
async fn openai_search_omits_dropped_extra_body_fields_from_both_requests() {
    let (first, followup) = web_search_requests(DROP_VENDOR_FLAG, WEB_SEARCH).await;
    assert_eq!(first.passthrough["keep"], 1_u64);
    assert!(!first.passthrough.contains_key("vendor_flag"));
    assert!(!first.passthrough.contains_key("extra_body"));
    assert_eq!(followup.passthrough["keep"], 1_u64);
    assert!(!followup.passthrough.contains_key("vendor_flag"));
    assert!(!followup.passthrough.contains_key("extra_body"));
}

#[tokio::test]
async fn openai_search_restores_the_dropped_description_on_the_followup() {
    // The config loader only accepts flat deployment drops. Nested paths belong on the request.
    let ask = WEB_SEARCH.replace(
        r#""routed""#,
        r#""routed","additional_drop_params":["tools[0].function.description"]"#,
    );
    let (first, followup) = web_search_requests("", &ask).await;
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
    "_agentic_loop_depth":1,
    "_agentic_loop_fingerprints":["earlier"],
    "id":"completion",
    "stream_options":{"include_usage":true},
    "drop_params":false,
    "additional_drop_params":["tools[0].function.strict"],
    "allowed_openai_params":["temperature"],
    "tools":[{"type":"function","function":{"name":"lookup","strict":true}}],
    "temperature":0.2
}"#;

// Exercise the SDK's real model mapper without sending a provider request for an invalid input.
async fn prepared(input: &str, drops: &[&str]) -> Result<JsonMap, CompletionRequestError> {
    let address = SocketAddr::from(([127_u8, 0, 0, 1], 8080));
    let model = "openai/gpt-4o-mini";
    let (_app, state, _logging) = hooked_app(model, address, "").await;
    let client = Client::from_server(&state).unwrap();
    let mut deployment = state.executor.deployments[0].clone();
    let mut request: RequestMap = serde_json::from_str(input)?;
    request.insert("model".to_owned(), Json::Text(model.to_owned()));
    request.insert(
        "messages".to_owned(),
        serde_json::from_str(r#"[{"role":"user","content":"start"}]"#)?,
    );
    if !drops.is_empty() {
        request.insert(
            "additional_drop_params".to_owned(),
            serde_json::from_value(serde_json::to_value(drops)?)?,
        );
    }
    let attempt = ProviderAttempt::new(&mut deployment, &mut request, &client.calls, None)
        .await
        .unwrap();
    request.shift_remove("_betterlite_startup_index");
    let deadline = Deadline(deployment.timeout);
    let bridge = client.bridge();
    let calls = Arc::clone(&client.calls);
    let target = client
        .target(deployment, &bridge, &deadline, calls)
        .unwrap();
    let args = serde_json::from_value(serde_json::to_value(request)?)?;
    let ready = Box::pin(prepare_acompletion(&args, &target.settings, &target.ports)).await;
    drain_tasks(&state).await;
    let PreparedCompletion::Dispatch(call) = ready? else {
        panic!("expected an OpenAI dispatch");
    };
    let mut body = ChatRequest::parse(&chat_body(&call).unwrap()).unwrap();
    attempt.prepare(&mut body);
    Ok(attempt.take_inputs().unwrap().unwrap().params)
}

#[tokio::test]
async fn openai_search_receives_caller_metadata_and_only_the_kept_tool_fields() {
    let request: RequestMap = serde_json::from_str(SEARCH_OPTIONS).unwrap();
    let params = prepared(SEARCH_OPTIONS, &[]).await.unwrap();
    let kwargs = provider_kwargs(&request, "gpt-4o-mini", None, None, &BTreeMap::new()).unwrap();
    assert_eq!(params.len(), 3);
    assert!(!params.contains_key("stream_options"));
    assert!(!kwargs.contains_key("stream_options"));
    assert_eq!(params["extra_body"].get(), "{}");
    assert_eq!(params["temperature"].get(), "0.2");
    let expected = r#"[{"type":"function","function":{"name":"lookup"}}]"#;
    assert_eq!(
        serde_json::from_str::<Json>(params["tools"].get()).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
    assert!(!kwargs.contains_key("additional_drop_params"));
    assert!(!kwargs.contains_key("allowed_openai_params"));
    assert_eq!(kwargs["drop_params"].get(), "false");
    assert_eq!(
        kwargs["metadata"].get(),
        serde_json::to_string(&request["metadata"]).unwrap()
    );
    assert_eq!(kwargs["litellm_metadata"].get(), r#"{"session_id":"abc"}"#);
    assert!(!kwargs.contains_key("litellm_params"));
    assert!(!kwargs.contains_key("_litellm_internal"));
    assert!(!kwargs.contains_key("_betterlite_startup_index"));
    assert_eq!(kwargs["litellm_trace_id"].get(), r#""trace""#);
    assert_eq!(kwargs["completion_call_id"].get(), r#""completion""#);
    assert!(!kwargs.contains_key("id"));
    assert!(!kwargs.contains_key("max_agentic_loops"));
    assert!(!kwargs.contains_key("_agentic_loop_depth"));
    assert!(!kwargs.contains_key("_agentic_loop_fingerprints"));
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
#[tokio::test]
async fn openai_hook_sees_the_merged_extra_body(
    #[case] input: &str,
    #[case] dropped: &[&str],
    #[case] expected: &str,
) {
    let params = prepared(input, dropped).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Json>(&serde_json::to_string(&params).unwrap()).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[tokio::test]
async fn openai_null_extra_body_cannot_replace_the_merged_provider_fields() {
    let request = serde_json::from_str(r#"{"extra_body":null,"vendor":0}"#).unwrap();
    let params = prepared(r#"{"extra_body":null,"vendor":0}"#, &[])
        .await
        .unwrap();
    let kwargs = provider_kwargs(&request, "gpt-4o-mini", None, None, &BTreeMap::new()).unwrap();
    assert!(!kwargs.contains_key("extra_body"));
    assert_eq!(params["extra_body"].get(), r#"{"vendor":0}"#);
}

#[tokio::test]
async fn openai_hook_rejects_an_invalid_extra_body() {
    let error = prepared(r#"{"extra_body":[]}"#, &[]).await.unwrap_err();
    assert_eq!(error.to_string(), "extra_body must be an object");
}

#[tokio::test]
async fn openai_invalid_nested_drop_returns_the_path_error() {
    let path = format!("tools.{}", "x".repeat(512));
    let result = prepared("{}", &[&path]).await;
    assert!(matches!(
        result,
        Err(CompletionRequestError::NestedDrops(_))
    ));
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

async fn regional_attempt(
    provider: Adapter,
    request: &mut RequestMap,
) -> Result<ProviderAttempt, ProviderStepError> {
    let (_app, state) = inputs::configured_gateway(
        "      api_base: https://eu.api.openai.com/v1\n",
        inputs::REGIONAL,
    )
    .await;
    let client = Client::from_server(&state).unwrap();
    let mut deployment = state.executor.deployments[0].clone();
    deployment.provider = provider;
    let attempt = ProviderAttempt::new(&mut deployment, request, &client.calls, None).await;
    drain_tasks(&state).await;
    attempt
}

#[rstest]
#[case::openai(Adapter::OpenAi { model: "gpt-4o-mini".to_owned() }, true)]
#[case::other(Adapter::Unsupported { model: "anthropic/claude".to_owned() }, false)]
#[tokio::test]
async fn openai_adapter_alone_runs_the_provider_loop(
    #[case] provider: Adapter,
    #[case] runs: bool,
) {
    let (callback, agentic) = rerun_callback(Run::Patch);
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
    let base = Json::Text(inputs::REGIONAL.to_owned());
    let mut arguments = RequestMap::from([("api_base".to_owned(), base)]);
    let attempt = regional_attempt(provider, &mut arguments).await.unwrap();
    let mut request = ChatRequest::parse(ASK.as_bytes()).unwrap();
    attempt.prepare(&mut request);
    let result = run_provider_hooks(&call, &attempt, &[agentic], &continuation)
        .await
        .unwrap();
    assert_eq!(result.is_some(), runs);
    if runs {
        let gates = callback.gate_kwargs.lock().unwrap();
        assert_provider_defaults(&gates[0]);
    }
    let expected: &[&str] = if runs { &["gpt-4o-mini"] } else { &[] };
    assert_eq!(*continuation.models.lock().unwrap(), expected);
}

fn assert_provider_defaults(kwargs: &JsonMap) {
    assert_eq!(kwargs["force_timeout"].get(), "600");
    assert_eq!(kwargs["timeout"].get(), "600.0");
    assert_eq!(
        kwargs["api_base"].get(),
        r#""https://eu.api.openai.com/v1""#
    );
    assert_eq!(kwargs["data_residency"].get(), r#""eu""#);
    assert_eq!(kwargs["verbose"].get(), "false");
    assert_eq!(kwargs["use_litellm_proxy"].get(), "false");
    assert_eq!(kwargs["litellm_request_debug"].get(), "false");
    assert_eq!(kwargs["use_xai_oauth"].get(), "false");
    assert_eq!(kwargs["custom_prompt_dict"].get(), "{}");
    assert_eq!(kwargs["stream_response"].get(), "{}");
    assert_eq!(kwargs["model_alias_map"].get(), "{}");
    assert_eq!(kwargs["logger_fn"].get(), "null");
    assert!(!kwargs.contains_key("_agentic_loop_depth"));
}

#[rstest]
#[case::gpt5("gpt-5", None, 42)]
#[case::o_series("o3", None, 42)]
#[case::explicit_completion_limit("gpt-5-search-api", Some(23), 23)]
#[tokio::test]
async fn openai_reasoning_limits_keep_the_explicit_completion_limit(
    #[case] model: &str,
    #[case] completion_limit: Option<u32>,
    #[case] expected: u32,
) {
    let provider = Adapter::OpenAi {
        model: model.to_owned(),
    };
    let mut dispatch: RequestMap =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"start"}],"max_tokens":42}"#)
            .unwrap();
    dispatch.insert(
        "max_completion_tokens".to_owned(),
        serde_json::from_value(serde_json::to_value(completion_limit).unwrap()).unwrap(),
    );
    let attempt = regional_attempt(provider, &mut dispatch).await.unwrap();
    let mut request = ChatRequest::parse(&serde_json::to_vec(&dispatch).unwrap()).unwrap();
    attempt.prepare(&mut request);
    let inputs = attempt.take_inputs().unwrap().unwrap();
    assert_eq!(
        inputs.params["max_completion_tokens"].get(),
        expected.to_string()
    );
    assert!(!inputs.params.contains_key("max_tokens"));
}
