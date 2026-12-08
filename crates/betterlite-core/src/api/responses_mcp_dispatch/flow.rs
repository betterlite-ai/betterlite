use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;

use crate::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use crate::api::responses_create::bridge::{Created, StampedResponse};
use crate::api::responses_file_search_loop::ports::{ResponsesFollowUp, VectorStoreSearches};
use crate::api::responses_mcp_followup::output::append_mcp_output_items;
use crate::api::responses_mcp_followup::params::{
    follow_up_call, prepare_follow_up_call_params, prepare_initial_call_params,
};
use crate::api::responses_mcp_input::{
    FollowUpInputError, create_follow_up_input, is_persistence_disabled,
};
use crate::api::responses_mcp_results::McpToolResult;
// ast-grep-ignore: no-long-names
use crate::api::responses_mcp_tool_selection::extract_tool_calls_from_response as extract_calls;
use crate::api::responses_mcp_tool_selection::should_auto_execute_tools;
use crate::api::responses_provider_selection::ParameterMap;

use super::GatewayCreate;
use super::RefetchTools;
use super::ResponsesMcpDispatch as Service;
use super::error::DispatchError;
use super::execute::{ExecuteOps as _, initial_diagnostic};
use super::file_search::FileSearchOps as _;
use super::params::mcp_call_params;
use super::prepare::{PreparedTools, file_search_runs, prepare_tools};
use super::records::{
    DispatchCall, DispatchDiagnostic, ResponsesMcpAnswer, ResponsesMcpDispatchInput,
    ResponsesMcpDispatchResult, ResponsesMcpHandled,
};
use super::streaming::StreamingOps as _;

// the request state every branch of one dispatch call reads
pub(super) struct RoundContext<'call> {
    pub(super) input: &'call ResponsesMcpDispatchInput,
    pub(super) tools: &'call PreparedTools,
    pub(super) params: &'call ParameterMap,
}

// the first provider answer and the tool results that decide whether a follow-up runs
struct InitialRound<'call> {
    input: &'call ResponsesMcpDispatchInput,
    tools: &'call PreparedTools,
    call: &'call DispatchCall,
    response: &'call ResponsesApiResponse,
    tool_results: &'call [McpToolResult],
}

impl<Create, FollowUp, Searches, Refetch> Service<'_, Create, FollowUp, Searches, Refetch>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Refetch: RefetchTools,
{
    // the two dispatch arms in LiteLLM's order, then the base call when neither applies (main.py:1003-L1008)
    pub async fn run(
        &self,
        input: &ResponsesMcpDispatchInput,
    ) -> Result<
        ResponsesMcpDispatchResult,
        DispatchError<Create::Error, FollowUp::Error, Refetch::Error>,
    > {
        let tools = prepare_tools(input)?;
        if !input.skip_mcp_handler && tools.uses_gateway {
            let params = mcp_call_params(input);
            let context = RoundContext {
                input,
                tools: &tools,
                params: &params,
            };
            return self.gateway(&context).await;
        }
        if file_search_runs(&input.file_search) {
            return self.file_search(input).await;
        }
        Ok(ResponsesMcpDispatchResult::Direct)
    }

    async fn gateway(
        &self,
        context: &RoundContext<'_>,
    ) -> Result<
        ResponsesMcpDispatchResult,
        DispatchError<Create::Error, FollowUp::Error, Refetch::Error>,
    > {
        if context.input.call.stream.is_some_and(|flag| flag.0)
            && !context.tools.gateway_fields.is_empty()
        {
            return self.stream_round(context).await;
        }
        let mut diagnostics = Vec::new();
        let created = self.create_round(context, &mut diagnostics).await?;
        Ok(ResponsesMcpDispatchResult::Handled(Box::new(
            ResponsesMcpHandled {
                answer: ResponsesMcpAnswer::Created(created),
                diagnostics,
            },
        )))
    }

    // the first aresponses call, the tool round the answer may start and its follow-up
    async fn create_round(
        &self,
        context: &RoundContext<'_>,
        diagnostics: &mut Vec<DispatchDiagnostic>,
    ) -> Result<Created<()>, DispatchError<Create::Error, FollowUp::Error, Refetch::Error>> {
        let input = context.input;
        let should_auto_execute = should_auto_execute_tools(&context.tools.gateway_refs);
        let initial = DispatchCall {
            input: input.request.input.clone(),
            model: input.request.model.clone(),
            tools: context.tools.all.clone(),
            previous_response_id: input.request.previous_response_id.clone(),
            params: prepare_initial_call_params(context.params, should_auto_execute),
        };
        let created = self
            .create
            .create(&initial)
            .await
            .map_err(DispatchError::InitialCall)?;
        diagnostics.push(initial_diagnostic(&created));
        let stamped = match stamped_response(created) {
            Ok(stamped) => stamped,
            Err(other) => return Ok(other),
        };
        if !should_auto_execute {
            return Ok(Created::Responses(stamped));
        }
        let tool_calls = extract_calls(&stamped.response);
        if tool_calls.is_empty() {
            return Ok(Created::Responses(stamped));
        }
        let tool_results = self.execute(input, &tool_calls).await?;
        if tool_results.is_empty() {
            return Ok(Created::Responses(stamped));
        }
        self.follow_up(&InitialRound {
            input,
            tools: context.tools,
            call: &initial,
            response: &stamped.response,
            tool_results: &tool_results,
        })
        .await
    }

    // _create_follow_up_input and _make_follow_up_call plus the second tool listing (main.py:357-L414)
    async fn follow_up(
        &self,
        round: &InitialRound<'_>,
    ) -> Result<Created<()>, DispatchError<Create::Error, FollowUp::Error, Refetch::Error>> {
        let original = round
            .call
            .create_call()
            .map_err(DispatchError::CreateCall)?;
        let persistence_disabled = is_persistence_disabled(&original);
        let call = follow_up_request(round, persistence_disabled)?;
        let created = self
            .create
            .create(&call)
            .await
            .map_err(DispatchError::FollowUpCall)?;
        let stamped = match stamped_response(created) {
            Ok(stamped) => stamped,
            Err(other) => return Ok(other),
        };
        let mut final_response = stamped;
        let fetched = self
            .refetch
            .refetch(round.input)
            .await
            .map_err(DispatchError::Refetch)?;
        append_mcp_output_items(
            &mut final_response.response,
            &fetched_values(&fetched)?,
            round.tool_results,
            &self.ids,
        );
        Ok(Created::Responses(final_response))
    }
}

// the second listing hands its output items the same typed JSON the first listing produced (main.py:390-L401)
fn fetched_values(tools: &[McpTool]) -> Result<Vec<Json>, ResponseRewriteError> {
    let mut values: Vec<Json> = Vec::with_capacity(tools.len());
    for tool in tools {
        values.push(transcode(tool)?);
    }
    Ok(values)
}

// a create answer that is not a Responses response goes back unchanged (main.py:327, main.py:413)
fn stamped_response(created: Created<()>) -> Result<Box<StampedResponse>, Created<()>> {
    match created {
        Created::Responses(stamped) => Ok(stamped),
        other @ (Created::Raw(_) | Created::Live(_) | Created::Synthetic(_) | Created::Chat(_)) => {
            Err(other)
        }
    }
}

// the follow-up call LiteLLM builds from the first answer and its tool results (main.py:357-L386)
fn follow_up_request(
    round: &InitialRound<'_>,
    persistence_disabled: bool,
) -> Result<DispatchCall, FollowUpInputError> {
    let follow_up_input = create_follow_up_input(
        round.response,
        round.tool_results,
        Some(&round.input.request.input),
        persistence_disabled,
    )?;
    let original_stream = round.input.call.stream.is_some_and(|flag| flag.0);
    let params = prepare_follow_up_call_params(&round.call.params, original_stream);
    let response_id = if persistence_disabled {
        round.input.request.previous_response_id.clone()
    } else {
        Some(round.response.id.clone())
    };
    let call = follow_up_call(
        &follow_up_input,
        &round.input.request.model,
        round.tools.all.as_deref(),
        response_id.as_deref(),
        &params,
    );
    Ok(DispatchCall {
        input: call.input,
        model: call.model,
        tools: call.tools,
        previous_response_id: call.previous_response_id,
        params: call.kwargs,
    })
}
