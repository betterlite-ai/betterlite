#![cfg(test)]
mod edge_cases;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::{ResponseOutputItem, ResponsesApiResponse};
use secrecy::ExposeSecret as _;
use serde_json::Number;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_mcp_events::event::{EventField, StreamEvent};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_stream_driver::source::PrefetchedSource;

use super::error::StreamError;
use super::input::{BaseIterator, RoundDeps, RoundInput};
use super::log::{RoundDiagnostic, RoundLevel, RoundLog};
use super::provider::{InitialAnswer, InitialProvider, PayloadEvents, ProviderStream};
use super::round::ResponsesMcpStreamRound;
use super::step::{Phase, RoundEvent, RoundStep, SuppliedToolRound};

fn object(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(
        pairs
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn number(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn list(items: Vec<Json>) -> Json {
    Json::List(items)
}

fn event(value: &Json) -> ResponsesAPIStreamingResponse {
    transcode(value).expect("the scripted event converts")
}

fn lifecycle(kind: &str, id: &str, output: Vec<Json>) -> ResponsesAPIStreamingResponse {
    let response = object(vec![
        ("id", text(id)),
        ("created_at", number(1)),
        ("output", list(output)),
    ]);
    event(&object(vec![("type", text(kind)), ("response", response)]))
}

fn added(index: i64, item: Json) -> ResponsesAPIStreamingResponse {
    event(&object(vec![
        ("type", text("response.output_item.added")),
        ("output_index", number(index)),
        ("item", item),
    ]))
}

fn function_call(call_id: &str) -> Json {
    let mut pairs = vec![("type", text("function_call")), ("id", text("fc_1"))];
    pairs.extend([("call_id", text(call_id)), ("name", text("weather"))]);
    pairs.extend([("arguments", text("{}")), ("status", text("completed"))]);
    object(pairs)
}

fn message(id: &str) -> Json {
    let mut pairs = vec![("type", text("message")), ("id", text(id))];
    pairs.extend([("status", text("completed")), ("role", text("assistant"))]);
    pairs.push(("content", list(Vec::new())));
    object(pairs)
}

fn mcp_call() -> Json {
    object(vec![
        ("type", text("mcp_call")),
        ("id", text("mcp_1")),
        ("status", text("completed")),
        ("name", text("weather")),
        ("output", text("sunny")),
    ])
}

fn discovery(texts: &[&str]) -> Vec<StreamEvent> {
    texts
        .iter()
        .map(|text| {
            let Json::Object(fields) =
                serde_json::from_str::<Json>(text).expect("the discovery record parses")
            else {
                panic!("a discovery record is an object");
            };
            StreamEvent {
                fields: fields
                    .into_iter()
                    .map(|(name, value)| {
                        let wire =
                            serde_json::to_value(&value).expect("the discovery field converts");
                        (name, EventField::Json(wire))
                    })
                    .collect(),
            }
        })
        .collect()
}

fn stream(events: Vec<ResponsesAPIStreamingResponse>) -> BaseIterator {
    BaseIterator::Stream(Box::new(ScriptedEvents::new(events)))
}

fn response(id: &str, output: Vec<Json>) -> Box<ResponsesApiResponse> {
    let value = object(vec![
        ("id", text(id)),
        ("created_at", number(1)),
        ("output", list(output)),
    ]);
    Box::new(transcode(&value).expect("the scripted response converts"))
}

fn result(call_id: &str) -> McpToolResult {
    McpToolResult {
        tool_call_id: Some(call_id.to_owned()),
        result: String::from("sunny"),
        name: Some(String::from("weather")),
    }
}

fn pending() -> ResponseOutputItem {
    transcode(&mcp_call()).expect("the pending item converts")
}

fn field(event: &ResponsesAPIStreamingResponse, name: &str) -> Option<Json> {
    let Json::Object(fields) = transcode::<_, Json>(event).expect("the event converts") else {
        return None;
    };
    fields.get(name).cloned()
}

fn output_types(event: &ResponsesAPIStreamingResponse) -> Vec<String> {
    let Some(Json::Object(response)) = field(event, "response") else {
        panic!("a completion carries a response");
    };
    let Some(Json::List(items)) = response.get("output") else {
        panic!("a completion carries output");
    };
    items
        .iter()
        .map(|item| match item {
            Json::Object(fields) => match fields.get("type") {
                Some(Json::Text(kind)) => kind.clone(),
                _ => panic!("every output item names its type"),
            },
            _ => panic!("every output item is an object"),
        })
        .collect()
}

fn event_response_id(event: &ResponsesAPIStreamingResponse) -> Option<Json> {
    let Some(Json::Object(response)) = field(event, "response") else {
        return None;
    };
    response.get("id").cloned()
}

fn collected_id(round: &ResponsesMcpStreamRound) -> Option<&str> {
    round
        .collected_response
        .as_ref()
        .map(|item| item.id.as_str())
}

async fn created_frame(built: &mut Built) -> Option<Json> {
    let step = built.round.next_step().await.expect("a created frame");
    let RoundStep::Emit(RoundEvent::Base(event)) = step else {
        panic!("a created frame");
    };
    event_response_id(&event)
}

fn wire(step: &RoundStep) -> Option<String> {
    match step {
        RoundStep::Emit(RoundEvent::Base(event)) => match field(event, "type") {
            Some(Json::Text(kind)) => Some(kind),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        },
        RoundStep::Emit(RoundEvent::Discovery(record)) => match record.fields.get("type") {
            Some(EventField::Json(value)) => value.as_str().map(str::to_owned),
            Some(EventField::Item(_)) | None => None,
        },
        RoundStep::ExecuteTools(_) | RoundStep::Finished => None,
    }
}

#[derive(Default)]
struct RecordedLog(Mutex<Vec<RoundDiagnostic>>);

impl RecordedLog {
    fn diagnostics(&self) -> Vec<RoundDiagnostic> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn messages(&self) -> Vec<String> {
        self.diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.message.clone())
            .collect()
    }
}

impl RoundLog for RecordedLog {
    fn record(&self, diagnostic: RoundDiagnostic) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(diagnostic);
    }
}

struct ScriptedEvents(Mutex<VecDeque<ResponsesAPIStreamingResponse>>);

impl ScriptedEvents {
    fn new(events: Vec<ResponsesAPIStreamingResponse>) -> Self {
        Self(Mutex::new(VecDeque::from(events)))
    }
}

#[async_trait]
impl AsyncResponsesEventStream for ScriptedEvents {
    type Error = StreamError;

    async fn next_event(&mut self) -> Option<Result<ResponsesAPIStreamingResponse, StreamError>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .map(Ok)
    }
}

enum ProviderAnswer {
    Stream(ProviderStream),
    Complete(Box<ResponsesApiResponse>),
    Fail(StreamError),
}

#[derive(Default)]
struct MockProvider {
    answer: Mutex<Option<ProviderAnswer>>,
    calls: Mutex<Vec<ParameterMap>>,
}

impl MockProvider {
    fn script(&self, answer: ProviderAnswer) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
    }

    fn calls(&self) -> Vec<ParameterMap> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl InitialProvider for MockProvider {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        let answer = self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("the provider answer is scripted");
        match answer {
            ProviderAnswer::Stream(stream) => Ok(InitialAnswer::Stream(stream)),
            ProviderAnswer::Complete(response) => Ok(InitialAnswer::Complete(response)),
            ProviderAnswer::Fail(error) => Err(error),
        }
    }
}

struct Built {
    round: ResponsesMcpStreamRound,
    log: Arc<RecordedLog>,
    provider: Arc<MockProvider>,
}

fn build(
    params: &str,
    base: Option<BaseIterator>,
    mcp_events: Vec<StreamEvent>,
    tools: &str,
) -> Built {
    let log = Arc::new(RecordedLog::default());
    let provider = Arc::new(MockProvider::default());
    let input = RoundInput {
        base_iterator: base,
        mcp_events,
        tool_server_map: BTreeMap::new(),
        mcp_tools_with_litellm_proxy: serde_json::from_str(tools).expect("the tools parse"),
        user_api_key_auth: None,
        original_request_params: serde_json::from_str(params).expect("the params parse"),
        client_side_auth_header_name: String::from("x-mcp-auth"),
    };
    let deps = RoundDeps {
        provider: Arc::clone(&provider),
        log: Arc::clone(&log),
        ids: Arc::new(|| String::from("fixed")),
    };
    let round = ResponsesMcpStreamRound::new(input, deps).expect("the round builds");
    Built {
        round,
        log,
        provider,
    }
}

const IN_PROGRESS: &str = r#"{"type":"response.mcp_list_tools.in_progress","sequence_number":1,"output_index":0,"item_id":"mcp_1"}"#;
const COMPLETED: &str = r#"{"type":"response.mcp_list_tools.completed","sequence_number":2,"output_index":0,"item_id":"mcp_1"}"#;
const AUTO: &str = r#"[{"require_approval":"never"}]"#;

#[test]
fn constructor_defaults_and_headers() {
    let defaults = build("{}", None, Vec::new(), "[]");
    assert_defaults(&defaults.round);
    let params = r#"{"secret_fields":{"raw_headers":{"x-mcp-auth":"Bearer old","x-mcp-alpha-authorization":"Bearer scoped","authorization":"Bearer oauth"}},"tools":[{"type":"mcp","headers":{"x-mcp-alpha-x-api-key":"tool-key","x-client":"tool"}}]}"#;
    let merged = build(params, None, Vec::new(), "[]");
    assert_headers(&merged.round);
}

fn assert_defaults(round: &ResponsesMcpStreamRound) {
    assert_eq!(round.model, "unknown");
    assert_eq!(round.phase, Phase::InitialResponse);
    assert!(!round.finished);
    assert!(round.is_async);
    assert!(round.mcp_discovery_generated);
    assert_eq!(round.last_sequence_number, 0_i64);
    assert_eq!(round.round_index, 0_i64);
    assert_eq!(round.output_index_offset, 0_i64);
    assert_eq!(round.round_max_output_index, -1_i64);
    assert!(round.headers.raw_headers.is_none());
    assert!(round.mcp_discovery_events.is_empty());
    assert!(round.tool_execution_events.is_empty());
    assert!(round.composed_output.is_empty());
    assert!(round.pending_mcp_call_items.is_empty());
    assert!(round.tool_results.is_empty());
    assert!(round.initial_creation_error.is_none());
    assert!(round.stream_error.is_none());
    assert!(round.cached_response_id.is_none());
    assert!(round.collected_response.is_none());
    assert!(round.base_iterator.is_none());
    assert!(round.litellm_metadata.is_empty());
    assert!(round.custom_llm_provider.is_none());
    assert!(!round.should_auto_execute);
    assert!(!round.initial_events_emitted);
    assert!(!round.error_event_emitted);
}

fn assert_headers(round: &ResponsesMcpStreamRound) {
    let headers = &round.headers;
    let auth = headers
        .auth_header
        .as_ref()
        .map(|value| value.expose_secret());
    assert_eq!(auth, Some("Bearer old"));
    let raw = headers.raw_headers.as_ref().expect("the raw headers");
    assert_eq!(
        raw.get("x-mcp-auth").map(String::as_str),
        Some("Bearer old")
    );
    assert_eq!(
        raw.get("authorization").map(String::as_str),
        Some("Bearer oauth")
    );
    assert_eq!(raw.get("x-client").map(String::as_str), Some("tool"));
    let servers = headers
        .server_auth_headers
        .as_ref()
        .expect("the server headers");
    let alpha = servers.get("alpha").expect("the alpha server");
    let authorization = alpha
        .get("Authorization")
        .map(|value| value.expose_secret());
    assert_eq!(authorization, Some("Bearer scoped"));
    let api_key = alpha.get("x-api-key").map(|value| value.expose_secret());
    assert_eq!(api_key, Some("tool-key"));
    let oauth = headers.oauth2_headers.as_ref().expect("the oauth headers");
    assert_eq!(
        oauth
            .get("Authorization")
            .map(|value| value.expose_secret()),
        Some("Bearer oauth")
    );
}

#[tokio::test]
async fn list_tools_before_model() {
    let records = discovery(&[IN_PROGRESS, COMPLETED]);
    let base = stream(vec![
        added(0, message("msg_1")),
        lifecycle("response.created", "resp_1", Vec::new()),
    ]);
    let mut built = build("{}", Some(base), records.clone(), "[]");
    let first = built.round.next_step().await.expect("the item comes first");
    assert_eq!(wire(&first).as_deref(), Some("response.output_item.added"));
    let second = built
        .round
        .next_step()
        .await
        .expect("the in-progress record");
    assert_eq!(
        wire(&second).as_deref(),
        Some("response.mcp_list_tools.in_progress")
    );
    let third = built.round.next_step().await.expect("the completed record");
    assert_eq!(
        wire(&third).as_deref(),
        Some("response.mcp_list_tools.completed")
    );
    let fourth = built.round.next_step().await.expect("the next base event");
    assert_eq!(wire(&fourth).as_deref(), Some("response.created"));
    let end = built.round.next_step().await.expect("the base stream ends");
    assert!(matches!(end, RoundStep::Finished));
    assert_eq!(built.round.phase, Phase::Finished);
    let mut empty = build("{}", Some(stream(Vec::new())), Vec::new(), "[]");
    let ended = empty.round.next_step().await.expect("an empty stream ends");
    assert!(matches!(ended, RoundStep::Finished));
    assert_eq!(empty.round.phase, Phase::Finished);
    let mut missing = build("{}", None, records, "[]");
    missing.provider.script(ProviderAnswer::Fail(StreamError {
        status_code: None,
        message: String::from("no provider"),
    }));
    let drained = missing
        .round
        .next_step()
        .await
        .expect("the first record drains");
    assert_eq!(
        wire(&drained).as_deref(),
        Some("response.mcp_list_tools.in_progress")
    );
    let last = missing
        .round
        .next_step()
        .await
        .expect("the second record drains");
    assert_eq!(
        wire(&last).as_deref(),
        Some("response.mcp_list_tools.completed")
    );
    let end = missing
        .round
        .next_step()
        .await
        .expect("the failed round ends");
    assert!(matches!(end, RoundStep::Finished));
}

#[tokio::test]
async fn discovery_follows_first_item() {
    let base = stream(vec![
        lifecycle("response.created", "resp_1", Vec::new()),
        added(0, message("msg_1")),
    ]);
    let mut built = build("{}", Some(base), discovery(&[IN_PROGRESS, COMPLETED]), "[]");
    let mut kinds = Vec::new();
    loop {
        match built.round.next_step().await.expect("a step") {
            RoundStep::Emit(event) => kinds.push(wire(&RoundStep::Emit(event))),
            RoundStep::ExecuteTools(_) => panic!("a plain round executes no tools"),
            RoundStep::Finished => break,
        }
    }
    let wired: Vec<String> = kinds.into_iter().flatten().collect();
    assert_eq!(
        wired.join(","),
        "response.created,response.output_item.added,response.mcp_list_tools.in_progress,response.mcp_list_tools.completed"
    );
}

#[tokio::test]
async fn initial_response_tool_call() {
    let events = || {
        vec![
            added(0, function_call("call_1")),
            lifecycle(
                "response.completed",
                "resp_initial",
                vec![function_call("call_1")],
            ),
        ]
    };
    let mut auto = build("{}", Some(stream(events())), Vec::new(), AUTO);
    let forwarded = auto.round.next_step().await.expect("the item is forwarded");
    assert_eq!(
        wire(&forwarded).as_deref(),
        Some("response.output_item.added")
    );
    let transition = auto.round.next_step().await.expect("the completion defers");
    let RoundStep::ExecuteTools(response) = transition else {
        panic!("auto-execution hands the response to B954");
    };
    assert_eq!(response.id, "resp_initial");
    assert_eq!(auto.round.phase, Phase::ToolExecution);
    assert_eq!(collected_id(&auto.round), Some("resp_initial"));
    let mut plain = build("{}", Some(stream(events())), Vec::new(), "[]");
    let _ = plain
        .round
        .next_step()
        .await
        .expect("the item is forwarded");
    let completion = plain
        .round
        .next_step()
        .await
        .expect("the completion is forwarded");
    assert_eq!(wire(&completion).as_deref(), Some("response.completed"));
    assert_eq!(plain.round.phase, Phase::ContinueInitialResponse);

    let bare_event = event(&object(vec![("type", text("response.completed"))]));
    let mut bare = build("{}", Some(stream(vec![bare_event])), Vec::new(), AUTO);
    let step = bare.round.next_step().await.expect("a bare completion");
    assert_eq!(wire(&step).as_deref(), Some("response.completed"));
    assert_eq!(bare.round.phase, Phase::ToolExecution);
}

#[tokio::test]
async fn round_output_offset() {
    let base = stream(vec![
        lifecycle("response.created", "resp_initial", Vec::new()),
        added(0, function_call("call_1")),
        lifecycle("response.created", "resp_wrong", Vec::new()),
        added(1, message("msg_1")),
        lifecycle(
            "response.completed",
            "resp_initial",
            vec![function_call("call_1"), message("msg_1")],
        ),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), AUTO);
    assert_repaired_first_round(&mut built).await;
    let resumed = built
        .round
        .advance(offset_advance())
        .await
        .expect("the follow-up resumes");
    assert_follow_up_frames(&mut built, resumed).await;
    assert_eq!(built.round.output_index_offset, 3_i64);
    assert_eq!(built.round.round_max_output_index, 0_i64);
    assert!(built.round.pending_mcp_call_items.is_empty());
    assert_eq!(collected_id(&built.round), Some("resp_follow"));
    assert!(!built.round.tool_results_for_response);
    assert!(built.round.collected_response.is_none() || !built.round.tool_results_for_response);
}

#[tokio::test]
async fn output_index_width_sets_offset() {
    let base = stream(vec![
        added(0, function_call("call_1")),
        added(3, message("msg_1")),
        lifecycle(
            "response.completed",
            "resp_initial",
            vec![function_call("call_1"), message("msg_1")],
        ),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), AUTO);
    let _ = built.round.next_step().await.expect("the call item");
    let _ = built.round.next_step().await.expect("the wide item");
    let _ = built
        .round
        .next_step()
        .await
        .expect("the completion defers");
    let _ = built
        .round
        .advance(SuppliedToolRound {
            results: vec![result("call_1")],
            pending_mcp_call_items: vec![pending()],
            follow_up: None,
            failure: None,
        })
        .await
        .expect("the round ends");
    assert_eq!(built.round.output_index_offset, 5_i64);
}

#[tokio::test]
async fn repair_keeps_the_first_response_id() {
    let base = stream(vec![
        added(0, message("msg_1")),
        lifecycle("response.created", "resp_a", Vec::new()),
        lifecycle("response.created", "resp_b", Vec::new()),
        lifecycle("response.created", "resp_a", Vec::new()),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), "[]");
    let _ = built.round.next_step().await.expect("the item");
    assert_eq!(created_frame(&mut built).await, Some(text("resp_a")));
    assert_eq!(created_frame(&mut built).await, Some(text("resp_a")));
    assert_eq!(created_frame(&mut built).await, Some(text("resp_a")));
    let updates = built
        .log
        .messages()
        .iter()
        .filter(|message| message.starts_with("Updating response ID from "))
        .count();
    assert_eq!(updates, 1_usize);
}

#[tokio::test]
async fn whole_response_base() {
    let mut plain = build("{}", None, Vec::new(), "[]");
    plain.round.base_iterator = Some(BaseIterator::Complete(response("resp_plain", Vec::new())));
    let ended = plain
        .round
        .next_step()
        .await
        .expect("a plain whole response ends");
    assert!(matches!(ended, RoundStep::Finished));
    assert_eq!(plain.round.phase, Phase::Finished);
    assert!(plain.round.collected_response.is_none());

    let mut quiet = build("{}", None, Vec::new(), AUTO);
    quiet.round.base_iterator = Some(BaseIterator::Complete(response("resp_quiet", Vec::new())));
    let ended = quiet
        .round
        .next_step()
        .await
        .expect("a quiet whole response ends");
    assert!(matches!(ended, RoundStep::Finished));
    assert_eq!(quiet.round.phase, Phase::Finished);
    assert!(quiet.round.base_iterator.is_none());
    assert_eq!(collected_id(&quiet.round), Some("resp_quiet"));
    assert!(quiet.round.collected_response.is_none() || !quiet.round.tool_results_for_response);

    let mut working = build("{}", None, Vec::new(), AUTO);
    working.round.base_iterator = Some(BaseIterator::Complete(response(
        "resp_working",
        vec![function_call("call_1")],
    )));
    let transition = working
        .round
        .next_step()
        .await
        .expect("the whole response defers");
    let RoundStep::ExecuteTools(tool_round) = transition else {
        panic!("auto-execution hands the whole response to B954");
    };
    assert_eq!(tool_round.id, "resp_working");
    assert_eq!(working.round.phase, Phase::ToolExecution);
    let supplied = SuppliedToolRound {
        results: vec![result("call_1")],
        pending_mcp_call_items: vec![pending()],
        follow_up: None,
        failure: None,
    };
    let ended = working
        .round
        .advance(supplied)
        .await
        .expect("the whole response round ends");
    assert!(matches!(ended, RoundStep::Finished));
    assert!(working.round.collected_response.is_some() && working.round.tool_results_for_response);
    assert_eq!(working.round.output_index_offset, 2_i64);
    assert_eq!(working.round.composed_output.len(), 1);

    let mut orphan = build("{}", None, Vec::new(), "[]");
    orphan.round.stream_error = Some(StreamError {
        status_code: None,
        message: String::from("boom"),
    });
    let frame = orphan
        .round
        .advance(SuppliedToolRound {
            results: Vec::new(),
            pending_mcp_call_items: Vec::new(),
            follow_up: None,
            failure: None,
        })
        .await
        .expect("the orphan advance reports");
    assert_eq!(wire(&frame).as_deref(), Some("error"));
}

async fn assert_repaired_first_round(built: &mut Built) {
    let _created = built.round.next_step().await.expect("the created frame");
    let _call = built
        .round
        .next_step()
        .await
        .expect("the function call frame");
    let repaired = built
        .round
        .next_step()
        .await
        .expect("the wrong id is repaired");
    let RoundStep::Emit(RoundEvent::Base(repaired)) = repaired else {
        panic!("a repaired base event");
    };
    let Some(Json::Object(inner)) = field(&repaired, "response") else {
        panic!("a response event");
    };
    assert_eq!(inner.get("id"), Some(&text("resp_initial")));
    let _other = built.round.next_step().await.expect("the message frame");
    let transition = built
        .round
        .next_step()
        .await
        .expect("the completion defers");
    assert!(matches!(transition, RoundStep::ExecuteTools(_)));
}

fn offset_advance() -> SuppliedToolRound {
    SuppliedToolRound {
        results: vec![result("call_1")],
        pending_mcp_call_items: vec![pending()],
        follow_up: Some(Box::new(ScriptedEvents::new(vec![
            lifecycle("response.created", "resp_follow", Vec::new()),
            lifecycle("response.in_progress", "resp_follow", Vec::new()),
            added(0, message("msg_2")),
            event(&object(vec![
                ("type", text("response.custom.event")),
                ("output_index", text("4")),
            ])),
            lifecycle("response.completed", "resp_follow", vec![message("msg_2")]),
        ]))),
        failure: None,
    }
}

async fn assert_follow_up_frames(built: &mut Built, resumed: RoundStep) {
    let RoundStep::Emit(RoundEvent::Base(shifted)) = resumed else {
        panic!("the follow-up added event");
    };
    assert_eq!(field(&shifted, "output_index"), Some(number(3)));
    let custom = built.round.next_step().await.expect("the custom event");
    let RoundStep::Emit(RoundEvent::Base(custom)) = custom else {
        panic!("the custom event");
    };
    assert_eq!(field(&custom, "output_index"), Some(text("4")));
    let final_chunk = built.round.next_step().await.expect("the final completion");
    let RoundStep::Emit(RoundEvent::Base(final_chunk)) = final_chunk else {
        panic!("the merged completion");
    };
    assert_eq!(
        output_types(&final_chunk),
        vec![
            String::from("message"),
            String::from("mcp_call"),
            String::from("message"),
        ]
    );
}

#[tokio::test]
async fn terminal_deferred() {
    let base = stream(vec![
        added(0, function_call("call_1")),
        lifecycle(
            "response.completed",
            "resp_initial",
            vec![function_call("call_1")],
        ),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), AUTO);
    let _forwarded = built
        .round
        .next_step()
        .await
        .expect("the item is forwarded");
    let transition = built
        .round
        .next_step()
        .await
        .expect("the completion defers");
    assert!(matches!(transition, RoundStep::ExecuteTools(_)));
    let supplied = SuppliedToolRound {
        results: vec![result("call_1")],
        pending_mcp_call_items: vec![pending()],
        follow_up: Some(Box::new(ScriptedEvents::new(vec![
            lifecycle("response.created", "resp_follow", Vec::new()),
            lifecycle("response.in_progress", "resp_follow", Vec::new()),
            added(0, message("msg_2")),
            lifecycle("response.completed", "resp_follow", vec![message("msg_2")]),
        ]))),
        failure: None,
    };
    let resumed = built
        .round
        .advance(supplied)
        .await
        .expect("the follow-up resumes");
    assert_eq!(
        wire(&resumed).as_deref(),
        Some("response.output_item.added")
    );
    assert_eq!(built.round.round_index, 1_i64);
    let final_chunk = built.round.next_step().await.expect("the final completion");
    let RoundStep::Emit(RoundEvent::Base(final_chunk)) = final_chunk else {
        panic!("the merged completion");
    };
    assert_eq!(
        output_types(&final_chunk),
        vec![String::from("mcp_call"), String::from("message")]
    );
    let end = built.round.next_step().await.expect("the round ends");
    assert!(matches!(end, RoundStep::Finished));
}

#[test]
fn stream_error_frame() {
    let mut built = build("{}", None, Vec::new(), "[]");
    built.round.last_sequence_number = 8_i64;
    built.round.stream_error = Some(StreamError {
        status_code: Some(502_u16),
        message: String::from("upstream failed"),
    });
    let frame = built.round.make_stream_error_event();
    assert_eq!(field(&frame, "type"), Some(text("error")));
    assert_eq!(field(&frame, "sequence_number"), Some(number(9)));
    let Some(Json::Object(error)) = field(&frame, "error") else {
        panic!("the frame carries an error");
    };
    assert_eq!(error.get("type"), Some(&text("mcp_gateway_error")));
    assert_eq!(error.get("code"), Some(&text("502")));
    assert_eq!(error.get("message"), Some(&text("upstream failed")));
    assert_eq!(error.get("param"), Some(&Json::Null));
    built.round.stream_error = None;
    let fallback = built.round.make_stream_error_event();
    let Some(Json::Object(error)) = field(&fallback, "error") else {
        panic!("the fallback carries an error");
    };
    assert_eq!(error.get("code"), Some(&text("internal_error")));
    assert_eq!(
        error.get("message"),
        Some(&text("MCP gateway stream failed"))
    );
    assert_eq!(field(&fallback, "type"), Some(text("error")));
}

#[tokio::test]
async fn initial_provider_http_stream() {
    assert_streaming_initial().await;
    assert_non_streaming_initial().await;
    assert_failing_initial().await;
}

async fn assert_streaming_initial() {
    let params = r#"{"model":"oracle-model","input":"hello","tools":[{"type":"mcp","server_label":"srv"}],"custom_llm_provider":"openai","stream":false}"#;
    let mut streaming = build(params, None, Vec::new(), "[]");
    streaming
        .provider
        .script(ProviderAnswer::Stream(ProviderStream {
            stream: Box::new(ScriptedEvents::new(vec![lifecycle(
                "response.created",
                "resp_1",
                Vec::new(),
            )])),
            model: Some(String::from("oracle-model")),
            litellm_metadata: Some(Params::new()),
            custom_llm_provider: Some(String::from("openai")),
            label: String::from("ResponsesAPIStreamingIterator"),
        }));
    let first = streaming
        .round
        .next_step()
        .await
        .expect("the stream starts");
    assert_eq!(wire(&first).as_deref(), Some("response.created"));
    assert_provider_params(&streaming.provider.calls()[0]);
    assert_eq!(streaming.round.model, "oracle-model");
    assert!(streaming.round.litellm_metadata.is_empty());
    assert_eq!(
        streaming.round.custom_llm_provider.as_deref(),
        Some("openai")
    );
    let messages = streaming.log.messages();
    assert!(messages.contains(&String::from("Making LLM call with 1 tools")));
    assert!(messages.contains(&String::from(
        "Created base iterator: ResponsesAPIStreamingIterator"
    )));
}

async fn assert_non_streaming_initial() {
    let mut complete = build("{}", None, Vec::new(), "[]");
    complete
        .provider
        .script(ProviderAnswer::Complete(response("resp_1", Vec::new())));
    let stopped = complete
        .round
        .next_step()
        .await
        .expect("a non-stream answer ends");
    assert!(matches!(stopped, RoundStep::Finished));
    assert_eq!(complete.round.phase, Phase::Finished);
    assert!(complete.round.base_iterator.is_none());
    assert!(complete.log.messages().contains(&String::from(
        "Got non-streaming response: ResponsesAPIResponse"
    )));
    assert!(
        complete
            .log
            .messages()
            .contains(&String::from("Making LLM call with 0 tools"))
    );
}

async fn assert_failing_initial() {
    let mut failing = build("{}", None, discovery(&[IN_PROGRESS]), "[]");
    failing.provider.script(ProviderAnswer::Fail(StreamError {
        status_code: Some(500_u16),
        message: String::from("boom"),
    }));
    let queued = failing
        .round
        .next_step()
        .await
        .expect("the record comes first");
    assert_eq!(
        wire(&queued).as_deref(),
        Some("response.mcp_list_tools.in_progress")
    );
    let drained = failing.round.next_step().await.expect("the failure ends");
    assert!(matches!(drained, RoundStep::Finished));
    assert_eq!(
        failing.round.initial_creation_error,
        Some(StreamError {
            status_code: Some(500_u16),
            message: String::from("boom"),
        })
    );
    assert!(failing.log.messages().contains(&String::from(
        "Error creating initial response iterator: boom"
    )));
    assert!(
        failing
            .log
            .diagnostics()
            .iter()
            .any(|item| item.level == RoundLevel::Traceback)
    );
}

fn assert_provider_params(params: &ParameterMap) {
    assert_eq!(params.get("model"), Some(&text_value("oracle-model")));
    assert_eq!(params.get("stream"), Some(&JsonValue::Bool(true)));
    assert_eq!(params.get("input"), Some(&text_value("hello")));
    assert_eq!(
        params.get("custom_llm_provider"),
        Some(&text_value("openai"))
    );
    assert!(matches!(params.get("tools"), Some(JsonValue::Array(items)) if items.len() == 1));
}

fn text_value(value: &str) -> JsonValue {
    JsonValue::Text(value.to_owned())
}

#[tokio::test]
async fn payload_events_decode_and_end_the_stream() {
    let created = lifecycle("response.created", "resp_1", Vec::new());
    let payload = serde_json::to_vec(&transcode::<_, Json>(&created).expect("the event converts"))
        .expect("the payload serializes");
    let frames = vec![Ok(payload), Ok(b"[DONE]".to_vec())];
    let mut events = PayloadEvents {
        source: Box::new(PrefetchedSource::new(frames)),
    };
    let decoded = events
        .next_event()
        .await
        .expect("a frame")
        .expect("a decoded event");
    assert_eq!(field(&decoded, "type"), Some(text("response.created")));
    assert!(events.next_event().await.is_none());
}
