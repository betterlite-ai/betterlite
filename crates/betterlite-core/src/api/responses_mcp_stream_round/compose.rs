use std::collections::BTreeSet;

use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::{ResponseOutputItem, ResponsesApiResponse};

use crate::api::responses_mcp_events::function_call::function_call_id;
// ast-grep-ignore: no-long-names
use crate::api::responses_mcp_tool_selection::extract_tool_calls_from_response as extract_calls;
use crate::api::responses_stream_hooks::events::{nested_response, nested_response_mut};

use super::error::RoundError;
use super::events::{has_type, output_index, shift_output_index};
use super::round::ResponsesMcpStreamRound;
use super::step::{Composition, Phase};

// The workspace denies multiple_inherent_impl, so round composition lives on this trait.
pub(crate) trait ComposeOps {
    fn compose_round_chunk(
        &mut self,
        event: ResponsesAPIStreamingResponse,
    ) -> Result<Composition, RoundError>;
    fn absorb_round(&mut self, response: &ResponsesApiResponse);
}

impl ComposeOps for ResponsesMcpStreamRound {
    // _compose_round_chunk: fold one event into the single public lifecycle.
    fn compose_round_chunk(
        &mut self,
        mut event: ResponsesAPIStreamingResponse,
    ) -> Result<Composition, RoundError> {
        let opener =
            has_type(&event, "response.created")? || has_type(&event, "response.in_progress")?;
        if self.round_index > 0_i64 && opener {
            return Ok(Composition::Suppressed);
        }
        if let Some(index) = output_index(&event)? {
            self.round_max_output_index = self.round_max_output_index.max(index);
            if self.output_index_offset != 0_i64 {
                shift_output_index(&mut event, self.output_index_offset)?;
            }
        }
        if !(self.should_auto_execute && has_type(&event, "response.completed")?) {
            return Ok(Composition::Emit(Box::new(event)));
        }
        let Some(collected) = nested_response(&event).cloned() else {
            self.phase = Phase::ToolExecution;
            return Ok(Composition::Emit(Box::new(event)));
        };
        self.phase = Phase::ToolExecution;
        let response = Box::new(collected);
        self.collected_response = Some(response.clone());
        if extract_calls(&response).is_empty() {
            self.tool_results_for_response = false;
            if !self.composed_output.is_empty()
                && let Some(nested) = nested_response_mut(&mut event)
            {
                let mut output = self.composed_output.clone();
                output.extend(response.output.iter().cloned());
                nested.output = output;
            }
            return Ok(Composition::Emit(Box::new(event)));
        }
        Ok(Composition::ExecuteTools(response))
    }

    // _absorb_round: bank a finished round, each answered function_call replaced by its mcp_call.
    fn absorb_round(&mut self, response: &ResponsesApiResponse) {
        let width = i64::try_from(response.output.len())
            .unwrap_or(i64::MAX)
            .max(self.round_max_output_index.saturating_add(1_i64));
        let answered: BTreeSet<String> = self
            .tool_results
            .iter()
            .filter_map(|result| result.tool_call_id.clone())
            .collect();
        let kept: Vec<ResponseOutputItem> = response
            .output
            .iter()
            .filter(|item| function_call_id(item).is_none_or(|id| !answered.contains(id)))
            .cloned()
            .collect();
        self.composed_output.extend(kept);
        let pending = i64::try_from(self.pending_mcp_call_items.len()).unwrap_or(i64::MAX);
        self.composed_output
            .append(&mut self.pending_mcp_call_items);
        self.output_index_offset = self
            .output_index_offset
            .saturating_add(width)
            .saturating_add(pending);
        self.round_max_output_index = -1_i64;
    }
}
