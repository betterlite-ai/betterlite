use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use serde::Serialize;

use crate::api::api_boundaries::{ApiBoundariesInput, ItemsBoundary};
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_events::call::{McpCallRequest, create_mcp_call_events};
use crate::api::responses_mcp_events::event::{EventField, McpEventKind, StreamEvent};
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::{
    McpToolCall, McpToolCallDetails, extract_tool_call_details,
};
// ast-grep-ignore: no-long-names
use crate::api::responses_mcp_tool_selection::extract_tool_calls_from_response as extract_calls;

use super::ResponsesMcpStreamLoop;
use super::error::LoopError;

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

impl ResponsesMcpStreamLoop<'_> {
    pub(super) async fn run_tools(
        &mut self,
        response: &ResponsesApiResponse,
    ) -> Result<(), LoopError> {
        match self.execute(response).await {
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
                | LoopError::Arguments),
            ) => {
                self.diagnostic_failure("Error in tool execution", &failure.to_string());
                self.input.round.tool_results.clear();
                self.input.round.tool_results_for_response = true;
                Ok(())
            }
        }
    }

    async fn execute(&mut self, response: &ResponsesApiResponse) -> Result<(), LoopError> {
        let calls = extract_calls(response);
        self.input
            .limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: calls.len().saturating_mul(6),
            }))?;
        let mut batch = self.prepare_batch(response, &calls)?;
        self.input.round.tool_call_round = self.input.round.tool_call_round.saturating_add(1);
        self.begin_calls(&mut batch)?;
        let result = self
            .input
            .executor
            .execute(&ResponsesMcpExecuteInput {
                tool_server_map: &self.input.round.tool_server_map,
                tool_calls: &calls,
                headers: &self.input.round.headers,
                context: &self.input.context,
            })
            .await;
        self.store_results(&mut batch, result)?;
        self.input.round.tool_results_for_response = true;
        Ok(())
    }

    fn prepare_batch(
        &self,
        response: &ResponsesApiResponse,
        calls: &[McpToolCall],
    ) -> Result<ToolEvents, LoopError> {
        Ok(ToolEvents {
            details: calls
                .iter()
                .map(extract_tool_call_details)
                .collect::<Result<_, _>>()?,
            locations: BTreeMap::new(),
            next_index: self.input.round.output_index_offset.saturating_add(
                i64::try_from(response.output.len())
                    .unwrap_or(i64::MAX)
                    .max(self.input.round.round_max_output_index.saturating_add(1)),
            ),
        })
    }

    fn store_results(
        &mut self,
        batch: &mut ToolEvents,
        result: Result<Vec<McpToolResult>, ExecuteError>,
    ) -> Result<(), LoopError> {
        self.input.round.tool_results = match result {
            Ok(results) => {
                self.input
                    .limits
                    .check(ApiBoundariesInput::Items(ItemsBoundary {
                        known_count: results.len(),
                    }))?;
                self.check_bytes(serde_json::to_vec(&results)?.len())?;
                self.complete_calls(batch, &results)?;
                results
            }
            Err(failure) => {
                self.diagnostic_failure("Error in tool execution", &failure.to_string());
                Vec::new()
            }
        };
        Ok(())
    }

    fn begin_calls(&mut self, batch: &mut ToolEvents) -> Result<(), LoopError> {
        for details in &batch.details {
            let (Some(name), Some(call_id)) = (&details.name, &details.call_id) else {
                continue;
            };
            if name.is_empty() || call_id.is_empty() {
                continue;
            }
            let location = (self.new_id("mcp"), batch.next_index);
            batch.next_index = batch.next_index.saturating_add(1);
            batch.locations.insert(call_id.clone(), location.clone());
            let item = call_item(details, location.0.clone(), "in_progress")?;
            self.events.push_back(transcode(&ItemEvent {
                r#type: "response.output_item.added",
                sequence_number: self.queue_sequence(),
                output_index: location.1,
                item: item.clone(),
            })?);
            let request = McpCallRequest {
                tool_name: item.name,
                arguments: item.arguments,
                result: None,
                base_item_id: Some(location.0),
                sequence_start: self.queue_sequence(),
                output_index: location.1,
            };
            let mut opening = create_mcp_call_events(&request, || (self.input.round.ids)())?;
            opening.pop();
            for event in opening {
                self.events.push_back(transcode(&event)?);
            }
        }
        Ok(())
    }

    fn complete_calls(
        &mut self,
        batch: &mut ToolEvents,
        results: &[McpToolResult],
    ) -> Result<(), LoopError> {
        for result in results {
            let location = result
                .tool_call_id
                .as_ref()
                .and_then(|id| batch.locations.get(id))
                .cloned()
                .unwrap_or_else(|| {
                    let index = batch.next_index;
                    batch.next_index = batch.next_index.saturating_add(1);
                    (self.new_id("mcp"), index)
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
                approval_request_id: self.new_id("mcpr"),
                error: None,
                output: result.result.clone(),
            };
            self.completed_event(item, location.1)?;
        }
        Ok(())
    }

    fn completed_event(&mut self, item: CompletedItem, output_index: i64) -> Result<(), LoopError> {
        let mut completed = StreamEvent::new(
            McpEventKind::CallCompleted,
            self.queue_sequence(),
            output_index,
        );
        completed.fields.insert(
            String::from("item_id"),
            EventField::from(item.call.id.as_str()),
        );
        self.events.push_back(transcode(&completed)?);
        self.input
            .round
            .pending_mcp_call_items
            .push(transcode(&item)?);
        self.events.push_back(transcode(&ItemEvent {
            r#type: "response.output_item.done",
            sequence_number: 1,
            output_index,
            item,
        })?);
        Ok(())
    }

    fn new_id(&self, prefix: &str) -> String {
        format!(
            "{prefix}_{}",
            (self.input.round.ids)().chars().take(8).collect::<String>()
        )
    }

    fn queue_sequence(&self) -> i64 {
        i64::try_from(self.events.len())
            .unwrap_or(i64::MAX)
            .saturating_add(1)
    }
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
