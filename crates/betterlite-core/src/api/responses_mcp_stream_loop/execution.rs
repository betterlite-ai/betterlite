use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use serde::Serialize;

use crate::api::api_boundaries::{ApiBoundariesInput, ItemsBoundary};
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_events::call::{McpCallRequest, create_mcp_call_events};
use crate::api::responses_mcp_events::event::{EventField, McpEventKind, StreamEvent};
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::{McpToolCallDetails, extract_tool_call_details};
// ast-grep-ignore: no-long-names
use crate::api::responses_mcp_tool_selection::extract_tool_calls_from_response as extract_calls;

use super::ResponsesMcpStreamLoop as StreamLoop;
use super::error::LoopError;
use super::followup::diagnostic_failure;

#[derive(Clone, Serialize)]
struct CallItem {
    id: String,
    r#type: &'static str,
    status: &'static str,
    arguments: String,
    name: String,
    server_label: &'static str,
}

#[derive(Serialize)]
struct CompletedItem {
    #[serde(flatten)]
    call: CallItem,
    approval_request_id: String,
    error: Option<String>,
    output: String,
}

#[derive(Serialize)]
struct ItemEvent<Item> {
    r#type: &'static str,
    sequence_number: i64,
    output_index: i64,
    item: Item,
}

struct ToolEvents {
    details: Vec<McpToolCallDetails>,
    locations: BTreeMap<String, (String, i64)>,
    next_index: i64,
}

pub(super) async fn run_tools(
    stream: &mut StreamLoop<'_>,
    response: &ResponsesApiResponse,
) -> Result<(), LoopError> {
    let outcome = async {
        let (mut batch, results) = execute(stream, response).await?;
        store_results(stream, &mut batch, results)
    }
    .await;
    match outcome {
        Ok(()) => Ok(()),
        Err(failure @ (LoopError::Limit(_) | LoopError::Cancelled | LoopError::Timeout(_))) => {
            Err(failure)
        }
        Err(
            failure @ (LoopError::Round(_)
            | LoopError::Rewrite(_)
            | LoopError::Event(_)
            | LoopError::Selection(_)
            | LoopError::Followup(_)
            | LoopError::Json(_)
            | LoopError::Arguments
            | LoopError::Execute(_)),
        ) => {
            diagnostic_failure(stream, "Error in tool execution", &failure.to_string());
            stream.input.round.tool_results.clear();
            stream.input.round.tool_results_for_response = true;
            Ok(())
        }
    }
}

async fn execute(
    stream: &mut StreamLoop<'_>,
    response: &ResponsesApiResponse,
) -> Result<(ToolEvents, Vec<McpToolResult>), LoopError> {
    let calls = extract_calls(response);
    stream
        .input
        .limits
        .check(ApiBoundariesInput::Items(ItemsBoundary {
            known_count: calls.len().saturating_mul(6),
        }))?;
    let mut batch = ToolEvents {
        details: calls
            .iter()
            .map(extract_tool_call_details)
            .collect::<Result<_, _>>()?,
        locations: BTreeMap::new(),
        next_index: stream.input.round.output_index_offset.saturating_add(
            i64::try_from(response.output.len())
                .unwrap_or(i64::MAX)
                .max(stream.input.round.round_max_output_index.saturating_add(1)),
        ),
    };
    stream.input.round.tool_call_round = stream.input.round.tool_call_round.saturating_add(1);
    begin_calls(stream, &mut batch)?;
    let request = ResponsesMcpExecuteInput {
        tool_server_map: &stream.input.round.tool_server_map,
        tool_calls: &calls,
        headers: &stream.input.round.headers,
        context: &stream.input.context,
    };
    let results = stream.input.executor.execute_tools(&request).await?;
    Ok((batch, results))
}

fn store_results(
    stream: &mut StreamLoop<'_>,
    batch: &mut ToolEvents,
    results: Vec<McpToolResult>,
) -> Result<(), LoopError> {
    stream
        .input
        .limits
        .check(ApiBoundariesInput::Items(ItemsBoundary {
            known_count: results.len(),
        }))?;
    stream.check_bytes(serde_json::to_vec(&results)?.len())?;
    for result in &results {
        complete_call(stream, batch, result)?;
    }
    stream.input.round.tool_results = results;
    stream.input.round.tool_results_for_response = true;
    Ok(())
}

fn begin_calls(stream: &mut StreamLoop<'_>, batch: &mut ToolEvents) -> Result<(), LoopError> {
    for details in &batch.details {
        let (Some(name), Some(call_id)) = (&details.name, &details.call_id) else {
            continue;
        };
        if name.is_empty() || call_id.is_empty() {
            continue;
        }
        let location = (new_id(stream, "mcp"), batch.next_index);
        batch.next_index = batch.next_index.saturating_add(1);
        batch.locations.insert(call_id.clone(), location.clone());
        let item = call_item(details, location.0.clone(), "in_progress")?;
        stream.events.push_back(transcode(&ItemEvent {
            r#type: "response.output_item.added",
            sequence_number: queue_sequence(stream),
            output_index: location.1,
            item: item.clone(),
        })?);
        let request = McpCallRequest {
            tool_name: item.name,
            arguments: item.arguments,
            result: None,
            base_item_id: Some(location.0),
            sequence_start: queue_sequence(stream),
            output_index: location.1,
        };
        let mut opening = create_mcp_call_events(&request, || (stream.input.round.ids)())?;
        opening.pop();
        for event in opening {
            stream.events.push_back(transcode(&event)?);
        }
    }
    Ok(())
}

fn complete_call(
    stream: &mut StreamLoop<'_>,
    batch: &mut ToolEvents,
    result: &McpToolResult,
) -> Result<(), LoopError> {
    let location = result
        .tool_call_id
        .as_ref()
        .and_then(|id| batch.locations.get(id))
        .cloned()
        .unwrap_or_else(|| {
            let index = batch.next_index;
            batch.next_index = batch.next_index.saturating_add(1);
            (new_id(stream, "mcp"), index)
        });
    let fallback = McpToolCallDetails {
        name: None,
        arguments: None,
        call_id: None,
    };
    let details = batch
        .details
        .iter()
        .find(|details| details.call_id == result.tool_call_id)
        .unwrap_or(&fallback);
    let item = CompletedItem {
        call: call_item(details, location.0.clone(), "completed")?,
        approval_request_id: new_id(stream, "mcpr"),
        error: None,
        output: result.result.clone(),
    };
    completed_event(stream, item, location.1)
}

fn completed_event(
    stream: &mut StreamLoop<'_>,
    item: CompletedItem,
    output_index: i64,
) -> Result<(), LoopError> {
    let mut completed = StreamEvent::new(
        McpEventKind::CallCompleted,
        queue_sequence(stream),
        output_index,
    );
    completed.fields.insert(
        String::from("item_id"),
        EventField::from(item.call.id.as_str()),
    );
    stream.events.push_back(transcode(&completed)?);
    stream
        .input
        .round
        .pending_mcp_call_items
        .push(transcode(&item)?);
    stream.events.push_back(transcode(&ItemEvent {
        r#type: "response.output_item.done",
        sequence_number: 1,
        output_index,
        item,
    })?);
    Ok(())
}

fn new_id(stream: &StreamLoop<'_>, prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        (stream.input.round.ids)()
            .chars()
            .take(8)
            .collect::<String>()
    )
}

fn queue_sequence(stream: &StreamLoop<'_>) -> i64 {
    i64::try_from(stream.events.len())
        .unwrap_or(i64::MAX)
        .saturating_add(1)
}

fn call_item(
    details: &McpToolCallDetails,
    id: String,
    status: &'static str,
) -> Result<CallItem, LoopError> {
    let arguments = match &details.arguments {
        None | Some(Json::Null) => String::from("{}"),
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(LoopError::Arguments);
        }
    };
    Ok(CallItem {
        id,
        r#type: "mcp_call",
        status,
        arguments,
        name: details
            .name
            .clone()
            .unwrap_or_else(|| String::from("unknown")),
        server_label: "litellm",
    })
}
