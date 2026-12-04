use std::collections::VecDeque;

use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::api::api_boundaries::{ApiBoundariesInput, EventBoundary, ItemsBoundary, JsonBoundary};
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_stream_round::step::{Phase, RoundStep};
use crate::api::responses_tool_namespaces::values::Fields;

use self::error::LoopError;
use self::records::{ResponsesMcpStreamLoopInput, ResponsesMcpStreamLoopResult};

pub mod error;
mod execution;
mod followup;
pub mod records;
mod tests;

pub const MAX_MCP_TOOL_CALL_ROUNDS: i64 = 5;

pub struct ResponsesMcpStreamLoop<'call> {
    input: ResponsesMcpStreamLoopInput<'call>,
    events: VecDeque<ResponsesAPIStreamingResponse>,
    followup_pending: bool,
    observed: usize,
    collected_bytes: usize,
    done: bool,
}

#[derive(Serialize, Deserialize)]
struct SequencedEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sequence_number: Option<i64>,
    // Event payloads remain owned by the event records crate.
    #[serde(flatten)]
    payload: Fields,
}

impl<'call> ResponsesMcpStreamLoop<'call> {
    pub fn new(input: ResponsesMcpStreamLoopInput<'call>) -> Result<Self, LoopError> {
        input.limits.check(ApiBoundariesInput::Json(JsonBoundary {
            known_bytes: serde_json::to_vec(&input.round.original_request_params)?.len(),
        }))?;
        Ok(Self {
            input,
            events: VecDeque::new(),
            followup_pending: false,
            observed: 0,
            collected_bytes: 0,
            done: false,
        })
    }

    pub async fn next(&mut self) -> Result<Option<ResponsesMcpStreamLoopResult>, LoopError> {
        if self.done {
            return Ok(None);
        }
        let cancellation = self.input.cancellation.clone();
        let duration = self.input.timeout;
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(LoopError::Cancelled),
            outcome = timeout(duration, self.next_inner()) => outcome.map_err(LoopError::from).and_then(|value| value),
        };
        if result.is_err() {
            self.done = true;
            self.events.clear();
            self.input.round.base_iterator = None;
        }
        result
    }

    async fn next_inner(&mut self) -> Result<Option<ResponsesMcpStreamLoopResult>, LoopError> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return self.emit(event).map(Some);
            }
            let step = if self.followup_pending {
                self.followup_pending = false;
                self.followup().await?
            } else {
                self.input.round.next_step().await?
            };
            match step {
                RoundStep::Emit(event) => return self.emit(transcode(&event)?).map(Some),
                RoundStep::ExecuteTools(response) => {
                    self.check_bytes(serde_json::to_vec(&response)?.len())?;
                    self.run_tools(&response).await?;
                    self.followup_pending = true;
                }
                RoundStep::Finished => {
                    self.done = true;
                    self.input.round.phase = Phase::Finished;
                    self.input.round.base_iterator = None;
                    if self.input.round.stream_error.is_some()
                        && !self.input.round.error_event_emitted
                    {
                        self.input.round.error_event_emitted = true;
                        return self
                            .emit(self.input.round.make_stream_error_event())
                            .map(Some);
                    }
                    return Ok(None);
                }
            }
        }
    }

    fn emit(
        &mut self,
        event: ResponsesAPIStreamingResponse,
    ) -> Result<ResponsesMcpStreamLoopResult, LoopError> {
        let mut wire: SequencedEvent = transcode(&event)?;
        if let Some(sequence) = wire.sequence_number {
            let last = &mut self.input.round.last_sequence_number;
            if sequence <= *last && *last > 0 {
                *last = last.saturating_add(1);
                wire.sequence_number = Some(*last);
            } else {
                *last = (*last).max(sequence);
            }
        }
        let normalized = transcode(&wire)?;
        self.observed = self.observed.saturating_add(1);
        self.input
            .limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: self.observed,
            }))?;
        self.input
            .limits
            .check(ApiBoundariesInput::Event(EventBoundary {
                known_bytes: serde_json::to_vec(&normalized)?.len(),
            }))?;
        Ok(ResponsesMcpStreamLoopResult { event: normalized })
    }

    fn check_bytes(&mut self, bytes: usize) -> Result<(), LoopError> {
        self.collected_bytes = self.collected_bytes.saturating_add(bytes);
        self.input
            .limits
            .check(ApiBoundariesInput::Json(JsonBoundary {
                known_bytes: self.collected_bytes,
            }))?;
        Ok(())
    }
}
