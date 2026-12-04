use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::{ResponseOutputItem, ResponsesApiResponse};
use serde::Serialize;

use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_mcp_events::event::StreamEvent;
use crate::api::responses_mcp_results::McpToolResult;

use super::error::StreamError;

// initial_response -> mcp_discovery -> (continue_initial_response <-> tool_execution) -> finished
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    InitialResponse,
    McpDiscovery,
    ContinueInitialResponse,
    ToolExecution,
    Finished,
}

// One client-visible frame: a provider event, or a pre-generated MCP discovery record.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum RoundEvent {
    Base(ResponsesAPIStreamingResponse),
    Discovery(StreamEvent),
}

// What B953 hands B954: emit a frame, run the collected round's tools, or end the stream.
#[derive(Debug)]
pub enum RoundStep {
    Emit(RoundEvent),
    ExecuteTools(Box<ResponsesApiResponse>),
    Finished,
}

// What B954 returns once the collected round's tools have run.
pub struct SuppliedToolRound {
    pub results: Vec<McpToolResult>,
    pub pending_mcp_call_items: Vec<ResponseOutputItem>,
    pub follow_up: Option<Box<dyn AsyncResponsesEventStream<Error = StreamError>>>,
    pub failure: Option<StreamError>,
}

// _compose_round_chunk's three outcomes.
pub(crate) enum Composition {
    Emit(Box<ResponsesAPIStreamingResponse>),
    Suppressed,
    ExecuteTools(Box<ResponsesApiResponse>),
}
