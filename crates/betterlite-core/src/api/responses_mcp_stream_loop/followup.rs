use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::response_input::ResponsesInput;
use serde::Deserialize;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_input::create_follow_up_input;
use crate::api::responses_mcp_stream_round::error::StreamError;
use crate::api::responses_mcp_stream_round::log::{RoundDiagnostic, RoundLevel};
use crate::api::responses_mcp_stream_round::provider::InitialAnswer;
use crate::api::responses_mcp_stream_round::step::{Phase, RoundStep, SuppliedToolRound};
use crate::api::responses_provider_selection::ParameterMap;

use super::error::LoopError;
use super::{MAX_MCP_TOOL_CALL_ROUNDS, ResponsesMcpStreamLoop};

#[derive(Deserialize)]
struct FollowupInput {
    input: Option<ResponsesInput>,
    store: Option<bool>,
}

impl ResponsesMcpStreamLoop<'_> {
    pub(super) async fn followup(&mut self) -> Result<RoundStep, LoopError> {
        let Some(response) = self.input.round.collected_response.as_ref() else {
            self.input.round.base_iterator = None;
            return Ok(RoundStep::Finished);
        };
        if !self.input.round.tool_results_for_response {
            self.input.round.base_iterator = None;
            self.input.round.phase = Phase::Finished;
            return Ok(RoundStep::Finished);
        }
        let answer = match self.followup_params(response) {
            Ok(request) => self.input.round.provider.create_initial(&request).await,
            Err(failure) => Err(StreamError {
                status_code: None,
                message: failure.to_string(),
            }),
        };
        self.install_followup(answer).await
    }

    async fn install_followup(
        &mut self,
        answer: Result<InitialAnswer, StreamError>,
    ) -> Result<RoundStep, LoopError> {
        let (follow_up, failure) = match answer {
            Ok(InitialAnswer::Stream(stream)) => (Some(stream.stream), None),
            Ok(InitialAnswer::Complete(_)) => (
                None,
                Some(StreamError {
                    status_code: None,
                    message: String::from("the streaming follow-up returned a complete response"),
                }),
            ),
            Err(failure) => {
                self.diagnostic_failure("Error creating follow-up iterator", &failure.message);
                (None, Some(failure))
            }
        };
        let supplied = SuppliedToolRound {
            results: std::mem::take(&mut self.input.round.tool_results),
            pending_mcp_call_items: Vec::new(),
            follow_up,
            failure,
        };
        Ok(self.input.round.advance(supplied).await?)
    }

    fn followup_params(&self, response: &ResponsesApiResponse) -> Result<ParameterMap, LoopError> {
        let round = &self.input.round;
        let original: FollowupInput = transcode(&round.original_request_params)?;
        let input = create_follow_up_input(
            response,
            &round.tool_results,
            original.input.as_ref(),
            original.store == Some(false),
        )?;
        let mut params = round.original_request_params.clone();
        params.insert(String::from("input"), transcode(&input)?);
        params.insert(String::from("stream"), JsonValue::Bool(true));
        params.remove("tool_choice");
        if round.tool_call_round >= MAX_MCP_TOOL_CALL_ROUNDS {
            params.remove("tools");
            round.log.record(RoundDiagnostic {
                level: RoundLevel::Warning,
                message: format!("MCP auto-execute hit MAX_MCP_TOOL_CALL_ROUNDS={MAX_MCP_TOOL_CALL_ROUNDS}; forcing a text-only follow-up."),
            });
        }
        Ok(params)
    }

    pub(super) fn diagnostic_failure(&self, stage: &str, message: &str) {
        self.input.round.log.record(RoundDiagnostic {
            level: RoundLevel::Error,
            message: format!("{stage}: {message}"),
        });
        self.input.round.log.record(RoundDiagnostic {
            level: RoundLevel::Traceback,
            message: message.to_owned(),
        });
    }
}
