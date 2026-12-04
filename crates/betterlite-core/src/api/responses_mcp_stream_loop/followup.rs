use std::mem::take;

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
use super::{MAX_MCP_TOOL_CALL_ROUNDS, ResponsesMcpStreamLoop as StreamLoop};

#[derive(Deserialize)]
struct FollowupInput {
    input: Option<ResponsesInput>,
    store: Option<bool>,
}

pub(super) async fn followup(stream: &mut StreamLoop<'_>) -> Result<RoundStep, LoopError> {
    let Some(response) = stream.input.round.collected_response.as_ref() else {
        stream.input.round.base_iterator = None;
        return Ok(RoundStep::Finished);
    };
    if !stream.input.round.tool_results_for_response {
        stream.input.round.base_iterator = None;
        stream.input.round.phase = Phase::Finished;
        return Ok(RoundStep::Finished);
    }
    let answer = match followup_params(stream, response) {
        Ok(request) => stream.input.round.provider.create_initial(&request).await,
        Err(failure) => Err(StreamError {
            status_code: None,
            message: failure.to_string(),
        }),
    };
    install_followup(stream, answer).await
}

async fn install_followup(
    stream: &mut StreamLoop<'_>,
    answer: Result<InitialAnswer, StreamError>,
) -> Result<RoundStep, LoopError> {
    let (follow_up, failure) = match answer {
        Ok(InitialAnswer::Stream(provider)) => (Some(provider.stream), None),
        Ok(InitialAnswer::Complete(_)) => (
            None,
            Some(StreamError {
                status_code: None,
                message: String::from("the streaming follow-up returned a complete response"),
            }),
        ),
        Err(failure) => {
            diagnostic_failure(
                stream,
                "Error creating follow-up iterator",
                &failure.message,
            );
            (None, Some(failure))
        }
    };
    let supplied = SuppliedToolRound {
        results: take(&mut stream.input.round.tool_results),
        pending_mcp_call_items: Vec::new(),
        follow_up,
        failure,
    };
    Ok(stream.input.round.advance(supplied).await?)
}

fn followup_params(
    stream: &StreamLoop<'_>,
    response: &ResponsesApiResponse,
) -> Result<ParameterMap, LoopError> {
    let round = &stream.input.round;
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
    params.shift_remove("tool_choice");
    if round.tool_call_round >= MAX_MCP_TOOL_CALL_ROUNDS {
        params.shift_remove("tools");
        round.log.record(RoundDiagnostic {
            level: RoundLevel::Warning,
            message: format!("MCP auto-execute hit MAX_MCP_TOOL_CALL_ROUNDS={MAX_MCP_TOOL_CALL_ROUNDS}; forcing a text-only follow-up."),
        });
    }
    Ok(params)
}

pub(super) fn diagnostic_failure(stream: &StreamLoop<'_>, stage: &str, message: &str) {
    stream.input.round.log.record(RoundDiagnostic {
        level: RoundLevel::Error,
        message: format!("{stage}: {message}"),
    });
    stream.input.round.log.record(RoundDiagnostic {
        level: RoundLevel::Traceback,
        message: message.to_owned(),
    });
}
