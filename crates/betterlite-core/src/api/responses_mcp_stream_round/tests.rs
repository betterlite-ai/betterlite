#![cfg(test)]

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
                None
                | Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
                ) => panic!("every output item names its type"),
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                panic!("every output item is an object")
            }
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
    let provider_deps: Arc<dyn InitialProvider> = Arc::<MockProvider>::clone(&provider);
    let log_deps: Arc<dyn RoundLog> = Arc::<RecordedLog>::clone(&log);
    let deps = RoundDeps {
        provider: provider_deps,
        log: log_deps,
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

include!("tests/compose.rs");
include!("tests/phase.rs");
include!("tests/provider.rs");
include!("tests/round.rs");
