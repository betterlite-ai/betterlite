#![cfg(test)]

use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::genai::chat_call::{
    CompletionCall, CompletionExecutor as _, ForwardedFields,
};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, GenericStream as _};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use betterlite_vertex::genai::session::Entry;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::adapter::{AdapterError, ChatAdapter};
use super::executors::{GenaiExecutor, SourceStream, genai_executors};
use super::{GoogleSdkCall, genai_call};
use crate::app::inference::router_routing::failure::stream_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const CONFIG: &str = include_str!("fixtures/config.yaml");
const GEMINI_ANSWER: &str = include_str!("fixtures/gemini_answer.json");
// git refuses a blank line at a file's end, so the blank line that ends the last event is added here
const GEMINI_STREAM: &str = concat!(include_str!("fixtures/gemini_stream.sse"), "\n");
const GEMINI_DENIED: &str = include_str!("fixtures/gemini_denied.json");
const CHAT_ANSWER: &str = include_str!("fixtures/chat_answer.json");
const CHAT_STREAM: &str = concat!(include_str!("fixtures/chat_stream.sse"), "\n");
const CHAT_BROKEN: &str = concat!(include_str!("fixtures/chat_broken.sse"), "\n");
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const SSE_HEADERS: [(&str, &str); 1] = [("content-type", "text/event-stream")];
const CONTENTS: &str = r#"[{"role":"user","parts":[{"text":"hi"}]}]"#;

struct Upstreams {
    gemini: Serving,
    openai: Serving,
    call: GoogleSdkCall,
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn upstream(status: &str, headers: &[(&str, &str)], body: &str) -> Serving {
    serve(reply(status, headers, body), Duration::ZERO).unwrap()
}

fn state_for(gemini: &Serving, openai: &Serving) -> Arc<ServerState> {
    let variables = environment();
    let source = CONFIG
        .replace("GEMINI_HOST", &gemini.address.to_string())
        .replace("OPENAI_HOST", &openai.address.to_string());
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, &variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn upstreams(gemini: Serving, openai: Serving) -> Upstreams {
    let state = state_for(&gemini, &openai);
    let call = GoogleSdkCall::new(&state, &environment(), Arc::clone(&state.executor)).unwrap();
    Upstreams {
        gemini,
        openai,
        call,
    }
}

fn idle() -> Serving {
    upstream("200 OK", &JSON_HEADERS, "{}")
}

fn data(model: &str, model_id: Option<&str>, base: &Serving) -> JsonMap {
    let mut fields: JsonMap = serde_json::from_str(&format!(
        r#"{{"model":"{model}","contents":{CONTENTS},"api_base":"http://{}","api_key":"studio-key"}}"#,
        base.address
    ))
    .unwrap();
    if let Some(id) = model_id {
        let metadata =
            serde_json::from_str(&format!(r#"{{"model_info":{{"id":"{id}"}}}}"#)).unwrap();
        fields.insert("litellm_metadata".to_owned(), metadata);
    }
    fields
}

fn logging(redactor: &Redactor) -> LoggingState {
    let init: LoggingInit = serde_json::from_str(
        r#"{"model":"gemini/gemini-2.0-flash","call_type":"agenerate_content","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":""}"#,
    )
    .unwrap();
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

async fn run(
    upstreams: &Upstreams,
    fields: JsonMap,
    entry: Entry,
) -> Result<MessagesOutcome, MessagesCallError> {
    let mut state = logging(&upstreams.call.session.redactor);
    Box::pin(upstreams.call.call(fields, &mut state, entry)).await
}

fn text_of<'map>(map: &'map JsonMap, key: &str) -> Option<&'map str> {
    map.get(key).and_then(JsonValue::as_str)
}

async fn frames(outcome: MessagesOutcome) -> (String, JsonMap) {
    let MessagesOutcome::Stream { source, hidden } = outcome else {
        panic!("the call answered no stream");
    };
    let items: Vec<_> = source.items.collect().await;
    let mut joined = String::new();
    for item in items {
        let StreamItem::Bytes(frame) = item.unwrap() else {
            panic!("a frame is not raw bytes");
        };
        joined.push_str(str::from_utf8(&frame).unwrap());
    }
    (joined, hidden)
}

fn failure(answer: Result<MessagesOutcome, MessagesCallError>) -> (Option<u16>, String) {
    let Err(MessagesCallError::Call(called)) = answer else {
        panic!("the call did not fail with a call failure");
    };
    (called.status, called.message)
}

#[tokio::test]
async fn call_sends_a_gemini_map_to_the_gemini_path_and_answers_its_json() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let parts = upstreams(gemini, idle());
    let fields = data("gemini/gemini-2.0-flash", Some("gemini-one"), &parts.gemini);
    let outcome = run(&parts, fields, Entry::Await).await.unwrap();
    let MessagesOutcome::Message { body, hidden } = outcome else {
        panic!("the call answered no message");
    };
    let expected: JsonMap = serde_json::from_str(GEMINI_ANSWER).unwrap();
    assert_eq!(body.get("candidates"), expected.get("candidates"));
    assert_eq!(text_of(&hidden, "model_id"), Some("gemini-one"));
    let sent = parts.gemini.finish().unwrap();
    assert!(
        sent.line
            .contains("/models/gemini-2.0-flash:generateContent"),
        "{}",
        sent.line
    );
    assert!(sent.body.contains("hi"), "{}", sent.body);
}

#[tokio::test]
async fn stream_entry_answers_the_frames_byte_for_byte() {
    let gemini = upstream("200 OK", &SSE_HEADERS, GEMINI_STREAM);
    let parts = upstreams(gemini, idle());
    let fields = data("gemini/gemini-2.0-flash", None, &parts.gemini);
    let outcome = run(&parts, fields, Entry::AwaitStream).await.unwrap();
    let (joined, hidden) = frames(outcome).await;
    assert_eq!(joined, GEMINI_STREAM);
    assert!(hidden.is_empty());
    let sent = parts.gemini.finish().unwrap();
    assert!(
        sent.line
            .contains("/models/gemini-2.0-flash:streamGenerateContent"),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn adapter_answers_a_chat_completion_in_google_shape() {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let parts = upstreams(idle(), openai);
    let fields = data("openai/oracle-model", Some("oracle-one"), &parts.openai);
    let outcome = run(&parts, fields, Entry::Await).await.unwrap();
    let MessagesOutcome::Message { body, hidden } = outcome else {
        panic!("the adapter answered no message");
    };
    let text = serde_json::to_string(&body).unwrap();
    assert!(body.contains_key("candidates"), "{text}");
    assert!(text.contains("bridged"), "{text}");
    assert_eq!(text_of(&hidden, "model_id"), Some("oracle-one"));
    // the call's api_base (no /v1) and api_key replace the deployment's, as litellm.acompletion's kwargs do
    let sent = parts.openai.finish().unwrap();
    assert_eq!(sent.line, "POST /chat/completions HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer studio-key"), "{head}");
    assert!(!head.contains("openai-organization"), "{head}");
}

// the router's id finds the chat row first, and the call's model finds it when no id matches
#[rstest]
#[case::by_id("openai/unlisted-model", Some("oracle-one"))]
#[case::by_model("openai/oracle-model", Some("request-scoped-id"))]
#[case::by_model_without_an_id("openai/oracle-model", None)]
#[tokio::test]
async fn adapter_finds_the_deployment_by_id_then_by_model(
    #[case] model: &str,
    #[case] model_id: Option<&str>,
) {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let parts = upstreams(idle(), openai);
    let mut fields = data(model, model_id, &parts.openai);
    // without the call's base and key, the request shows which row was picked
    fields.remove("api_base");
    fields.remove("api_key");
    run(&parts, fields, Entry::Await).await.unwrap();
    let sent = parts.openai.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.contains("authorization: bearer deployment-key"),
        "{head}"
    );
}

#[tokio::test]
async fn adapter_sends_the_callers_organization() {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let parts = upstreams(idle(), openai);
    let mut fields = data("openai/oracle-model", Some("oracle-one"), &parts.openai);
    fields.insert("organization".to_owned(), JsonValue::from("org-7"));
    run(&parts, fields, Entry::Await).await.unwrap();
    let head = parts.openai.finish().unwrap().head.to_ascii_lowercase();
    assert!(head.contains("openai-organization: org-7"), "{head}");
}

#[rstest]
#[case::refused(r#"{"x-trace":"t-1"}"#, true)]
#[case::empty("{}", false)]
#[tokio::test]
async fn adapter_refuses_extra_headers_by_name(#[case] headers: &str, #[case] refused: bool) {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let parts = upstreams(idle(), openai);
    let mut fields = data("openai/oracle-model", Some("oracle-one"), &parts.openai);
    fields.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(headers).unwrap(),
    );
    let answer = run(&parts, fields, Entry::Await).await;
    assert_eq!(answer.is_err(), refused);
    if refused {
        let (status, message) = failure(answer);
        assert_eq!(status, Some(500));
        assert!(message.contains("extra_headers"), "{message}");
        assert!(matches!(
            parts.openai.finish(),
            Err(FixtureError::NoRequest)
        ));
    }
}

#[rstest]
#[case::done(CHAT_STREAM, "after-done")]
#[case::unreadable_chunk(CHAT_BROKEN, "after-error")]
#[tokio::test]
async fn adapter_stream_ends_when_the_chat_stream_ends(#[case] body: &str, #[case] dropped: &str) {
    let openai = upstream("200 OK", &SSE_HEADERS, body);
    let parts = upstreams(idle(), openai);
    let fields = data("openai/oracle-model", Some("oracle-one"), &parts.openai);
    let outcome = run(&parts, fields, Entry::AwaitStream).await.unwrap();
    let (joined, _hidden) = frames(outcome).await;
    assert!(joined.contains("bridged"), "{joined}");
    assert!(!joined.contains(dropped), "{joined}");
    let sent = parts.openai.finish().unwrap();
    assert!(sent.body.contains(r#""stream":true"#), "{}", sent.body);
}

#[rstest]
#[case::awaited(Entry::Await)]
#[case::streamed(Entry::AwaitStream)]
#[tokio::test]
async fn adapter_without_a_matching_deployment_answers_the_acompletion_error(#[case] entry: Entry) {
    let openai = idle();
    let parts = upstreams(idle(), openai);
    let fields = data("openai/unlisted-model", Some("unlisted-id"), &parts.openai);
    let (status, message) = failure(run(&parts, fields, entry).await);
    assert_eq!(status, Some(500));
    assert!(
        message.contains("Error calling litellm.acompletion for generate_content"),
        "{message}"
    );
    assert!(matches!(
        parts.openai.finish(),
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn provider_401_is_a_call_failure_with_status_401() {
    let gemini = upstream("401 Unauthorized", &JSON_HEADERS, GEMINI_DENIED);
    let parts = upstreams(gemini, idle());
    let fields = data("gemini/gemini-2.0-flash", Some("gemini-one"), &parts.gemini);
    let (status, message) = failure(run(&parts, fields, Entry::Await).await);
    assert_eq!(status, Some(401));
    assert_eq!(message, "gemini: the Vertex AI credentials were rejected");
}

#[test]
fn data_split_takes_the_named_arguments_and_keeps_the_rest_as_kwargs() {
    let fields: JsonMap = serde_json::from_str(&format!(
        r#"{{"model":"gemini/gemini-2.0-flash","contents":{CONTENTS},"config":{{"temperature":0.5}},"tools":[],"extra_headers":{{"x-probe":"1"}},"extra_query":{{"alt":"sse"}},"extra_body":{{"labels":{{}}}},"timeout":2.5,"custom_llm_provider":"gemini","stream":true,"vertex_project":"probe-project","litellm_call_id":"call-9"}}"#
    ))
    .unwrap();
    let call = genai_call(fields).unwrap();
    assert_eq!(call.model, "gemini/gemini-2.0-flash");
    assert!(call.config.is_some());
    assert!(call.tools.is_some());
    assert!(call.extra_headers.is_some());
    assert!(call.extra_query.is_some());
    assert!(call.extra_body.is_some());
    assert_eq!(call.timeout().unwrap(), Some(Duration::from_millis(2500)));
    assert_eq!(call.custom_llm_provider.as_deref(), Some("gemini"));
    let mut kept: Vec<&str> = call.kwargs.keys().map(String::as_str).collect();
    kept.sort_unstable();
    assert_eq!(kept, vec!["litellm_call_id", "stream", "vertex_project"]);
}

#[test]
fn data_without_contents_is_a_typed_failure() {
    let fields: JsonMap = serde_json::from_str(r#"{"model":"gemini/gemini-2.0-flash"}"#).unwrap();
    let Err(class) = genai_call(fields) else {
        panic!("a call without contents was accepted");
    };
    assert_eq!(class.metadata().status_code, 500);
}

#[tokio::test]
async fn negative_timeout_fails_before_any_request() {
    let gemini = idle();
    let parts = upstreams(gemini, idle());
    let mut fields = data("gemini/gemini-2.0-flash", None, &parts.gemini);
    fields.insert("timeout".to_owned(), JsonValue::from(-1_i32));
    let (status, _message) = failure(run(&parts, fields, Entry::Await).await);
    assert_eq!(status, Some(500));
    assert!(matches!(
        parts.gemini.finish(),
        Err(FixtureError::NoRequest)
    ));
}

#[rstest]
#[case::no_deployment(false, "model id")]
#[case::blocking(true, "blocking")]
fn blocking_completion_answers_the_adapter_error(
    #[case] with_deployment: bool,
    #[case] named: &str,
) {
    let state = state_for(&idle(), &idle());
    let deployment = with_deployment.then(|| state.executor.deployments[0].clone());
    let adapter = ChatAdapter {
        executor: Arc::clone(&state.executor),
        deployment,
    };
    let call = CompletionCall {
        request: serde_json::from_str(r#"{"model":"oracle-model","messages":[]}"#).unwrap(),
        litellm_params: None,
        forwarded: ForwardedFields::default(),
    };
    let Err(error) = adapter.completion(call) else {
        panic!("the blocking completion answered");
    };
    assert!(error.to_string().contains(named), "{error}");
    assert_eq!(
        matches!(error, AdapterError::NoDeployment),
        !with_deployment
    );
}

#[tokio::test]
async fn genai_executors_answer_the_two_entry_names_in_order() {
    let parts = upstreams(idle(), idle());
    let names: Vec<String> = genai_executors(&Arc::new(parts.call))
        .into_iter()
        .map(|(name, _executor)| name)
        .collect();
    assert_eq!(names, vec!["agenerate_content", "agenerate_content_stream"]);
}

#[tokio::test]
async fn agenerate_content_executor_answers_json_with_the_router_model_id() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let parts = upstreams(gemini, idle());
    let fields = data("gemini/gemini-2.0-flash", Some("gemini-one"), &parts.gemini);
    let args = serde_json::from_value(JsonValue::Object(fields)).unwrap();
    let executors = genai_executors(&Arc::new(parts.call));
    let outcome = executors[0]
        .1
        .call(GenericRequest {
            call_type: "agenerate_content".to_owned(),
            args,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(body)) = outcome else {
        panic!("the executor answered no JSON object");
    };
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        panic!("the answer carries no hidden params");
    };
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text("gemini-one".to_owned()))
    );
    assert!(body.contains_key("candidates"));
    parts.gemini.finish().unwrap();
}

#[rstest]
#[case::await_call(Entry::Await, Some(false))]
#[case::stream_call(Entry::AwaitStream, Some(true))]
#[tokio::test]
async fn logging_init_takes_the_call_id_model_trace_and_metadata(
    #[case] entry: Entry,
    #[case] stream: Option<bool>,
) {
    let parts = upstreams(idle(), idle());
    let executor = GenaiExecutor {
        call: Arc::new(parts.call),
        entry,
        runtime: Arc::new(SdkRuntime {
            start: Instant::now(),
        }),
    };
    let args: RequestMap = serde_json::from_str(
        r#"{"model":"gemini/gemini-2.0-flash","litellm_call_id":"call-7","litellm_trace_id":"trace-7","litellm_metadata":{"user_api_key_alias":"alias"}}"#,
    )
    .unwrap();
    let init = executor.logging_init(&GenericRequest {
        call_type: "agenerate_content".to_owned(),
        args,
        logging: None,
        caller: None,
    });
    assert_eq!(init.litellm_call_id, "call-7");
    assert_eq!(init.model, "gemini/gemini-2.0-flash");
    assert_eq!(init.call_type, "agenerate_content");
    assert_eq!(init.litellm_trace_id.as_deref(), Some("trace-7"));
    assert_eq!(init.stream, stream);
    assert!(init.litellm_params.contains_key("metadata"));
    assert!(init.kwargs.contains_key("litellm_call_id"));
}

#[tokio::test]
async fn stream_executor_answers_the_frames_as_a_generic_stream() {
    let gemini = upstream("200 OK", &SSE_HEADERS, GEMINI_STREAM);
    let parts = upstreams(gemini, idle());
    let fields = data("gemini/gemini-2.0-flash", Some("gemini-one"), &parts.gemini);
    let args = serde_json::from_value(JsonValue::Object(fields)).unwrap();
    let executors = genai_executors(&Arc::new(parts.call));
    let outcome = executors[1]
        .1
        .call(GenericRequest {
            call_type: "agenerate_content_stream".to_owned(),
            args,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let GenericOutcome::Stream(mut source) = outcome else {
        panic!("the stream executor answered no stream");
    };
    assert_eq!(
        source.hidden_params().get("model_id"),
        Some(&Json::Text("gemini-one".to_owned()))
    );
    let mut joined = Vec::new();
    while let Some(frame) = source.next_chunk().await.unwrap() {
        joined.extend(frame);
    }
    assert_eq!(joined, GEMINI_STREAM.as_bytes());
}

#[tokio::test]
async fn source_stream_reads_text_and_bytes_and_fails_on_an_error() {
    let items = vec![
        Ok(StreamItem::Bytes(Bytes::from_static(b"data: one\n\n"))),
        Ok(StreamItem::Text("data: two\n\n".to_owned())),
        Err(stream_failure("the provider broke".to_owned())),
    ];
    let mut source = SourceStream {
        items: stream::iter(items).boxed(),
        hidden: HiddenParams::from([("model_id".to_owned(), Json::Text("probe".to_owned()))]),
    };
    assert_eq!(
        source.next_chunk().await.unwrap(),
        Some(b"data: one\n\n".to_vec())
    );
    assert_eq!(
        source.next_chunk().await.unwrap(),
        Some(b"data: two\n\n".to_vec())
    );
    let error = source.next_chunk().await.unwrap_err();
    assert!(error.to_string().contains("the provider broke"), "{error}");
    assert_eq!(source.hidden_params().len(), 1);
    assert!(!source.has_buffered_provider_output());
    assert!(source.chunks().is_none());
    assert!(source.messages().is_none());
    assert!(source.model().is_none());
}

#[tokio::test]
async fn closed_source_stream_answers_no_more_frames() {
    let items = vec![Ok(StreamItem::Bytes(Bytes::from_static(b"data: one\n\n")))];
    let mut source = SourceStream {
        items: stream::iter(items).boxed(),
        hidden: HiddenParams::new(),
    };
    source.close().await;
    assert_eq!(source.next_chunk().await.unwrap(), None);
}
