use std::sync::Arc;

use crate::api::responses_file_search_loop::ports::{ResponsesFollowUp, VectorStoreSearches};
use crate::api::responses_mcp_events::list_tools::{
    Diagnostic, DiagnosticLevel, ListToolsOutcome, create_mcp_list_tools_events,
};
use crate::api::responses_mcp_followup::records::McpStreamingPlan;
use crate::api::responses_mcp_followup::streaming::{
    StreamingError, StreamingRequest, create_mcp_streaming_response,
};
use crate::api::responses_mcp_stream_round::input::{RoundDeps, RoundInput};
use crate::api::responses_mcp_stream_round::phase::PhaseOps as _;
use crate::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;

use super::GatewayCreate;
use super::RefetchTools;
use super::ResponsesMcpDispatch as Service;
use super::error::DispatchError;
use super::flow::RoundContext;
use super::prepare::{discovered_tools, server_entries};
use super::records::{
    DispatchDiagnostic, ResponsesMcpAnswer, ResponsesMcpDispatchResult, ResponsesMcpHandled,
    ResponsesMcpStreaming,
};

// uuid.uuid4().hex[:8] behind the mcp_ item id (litellm_proxy_mcp_handler.py:1267)
const SHORT_ID_LENGTH: usize = 8;

// the stream branch's round and the diagnostics its discovery emitted before any event
type BuiltRound<CreateFailure, FollowFailure, RefetchFailure> = Result<
    (ResponsesMcpStreamRound, Vec<DispatchDiagnostic>),
    DispatchError<CreateFailure, FollowFailure, RefetchFailure>,
>;

pub(super) trait StreamingOps<CreateFailure, FollowFailure, RefetchFailure> {
    async fn stream_round(
        &self,
        context: &RoundContext<'_>,
    ) -> Result<
        ResponsesMcpDispatchResult,
        DispatchError<CreateFailure, FollowFailure, RefetchFailure>,
    >;

    fn build_round(
        &self,
        context: &RoundContext<'_>,
    ) -> BuiltRound<CreateFailure, FollowFailure, RefetchFailure>;

    fn streaming_plan(
        context: &RoundContext<'_>,
        outcome: &ListToolsOutcome,
    ) -> Result<McpStreamingPlan, DispatchError<CreateFailure, FollowFailure, RefetchFailure>>;
}

impl<Create, FollowUp, Searches, Refetch>
    StreamingOps<Create::Error, FollowUp::Error, Refetch::Error>
    for Service<'_, Create, FollowUp, Searches, Refetch>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Refetch: RefetchTools,
{
    // the stream and gateway branch answers first with the round's iterator (main.py:244-L271)
    async fn stream_round(
        &self,
        context: &RoundContext<'_>,
    ) -> Result<
        ResponsesMcpDispatchResult,
        DispatchError<Create::Error, FollowUp::Error, Refetch::Error>,
    > {
        let (mut round, diagnostics) = self.build_round(context)?;
        round.create_initial_stream().await;
        if let Some(error) = round.initial_creation_error.clone() {
            return Err(DispatchError::InitialStream(error));
        }
        Ok(ResponsesMcpDispatchResult::Handled(Box::new(
            ResponsesMcpHandled {
                answer: ResponsesMcpAnswer::Streaming(Box::new(ResponsesMcpStreaming { round })),
                diagnostics,
            },
        )))
    }

    fn build_round(
        &self,
        context: &RoundContext<'_>,
    ) -> BuiltRound<Create::Error, FollowUp::Error, Refetch::Error> {
        let generated = (self.ids)();
        let short: String = generated.chars().take(SHORT_ID_LENGTH).collect();
        let base_item_id = format!("mcp_{short}");
        let outcome = create_mcp_list_tools_events(
            &server_entries(&context.tools.gateway_fields),
            &base_item_id,
            &discovered_tools(&context.input.discovery.tools),
        );
        let diagnostics: Vec<DispatchDiagnostic> = outcome
            .diagnostics
            .iter()
            .map(dispatch_diagnostic)
            .collect();
        let plan = Self::streaming_plan(context, &outcome)?;
        let round = ResponsesMcpStreamRound::new(
            RoundInput {
                base_iterator: None,
                mcp_events: plan.mcp_events,
                tool_server_map: plan.tool_server_map,
                mcp_tools_with_litellm_proxy: plan.mcp_tools_with_litellm_proxy,
                user_api_key_auth: plan.auth,
                original_request_params: plan.request_params,
                client_side_auth_header_name: self.settings.client_side_auth_header_name.clone(),
            },
            RoundDeps {
                provider: Arc::clone(&self.provider),
                log: Arc::clone(&self.round_log),
                ids: Arc::clone(&self.ids),
            },
        )?;
        Ok((round, diagnostics))
    }

    // the request params the streaming round reads plus the auth its first event carries (main.py:244-L271)
    fn streaming_plan(
        context: &RoundContext<'_>,
        outcome: &ListToolsOutcome,
    ) -> Result<McpStreamingPlan, DispatchError<Create::Error, FollowUp::Error, Refetch::Error>>
    {
        create_mcp_streaming_response(&StreamingRequest {
            input: &context.input.request.input,
            model: &context.input.request.model,
            tools: context.tools.all.as_deref(),
            previous_response_id: context.input.request.previous_response_id.as_deref(),
            call_params: context.params,
            kwargs: &context.input.kwargs,
            mcp_tools_with_litellm_proxy: &context.tools.gateway_fields,
            mcp_discovery_events: &outcome.events,
            tool_server_map: &context.input.discovery.tool_server_map,
            auth: &context.input.auth,
        })
        .map_err(|error| match error {
            StreamingError::MetadataNotMapping => DispatchError::MetadataNotMapping,
        })
    }
}

fn dispatch_diagnostic(diagnostic: &Diagnostic) -> DispatchDiagnostic {
    match diagnostic.level {
        DiagnosticLevel::Debug => DispatchDiagnostic {
            level: String::from("debug"),
            message: diagnostic.message.clone(),
        },
        DiagnosticLevel::Error => DispatchDiagnostic {
            level: String::from("error"),
            message: diagnostic.message.clone(),
        },
        DiagnosticLevel::Traceback => DispatchDiagnostic {
            level: String::from("traceback"),
            message: diagnostic.message.clone(),
        },
    }
}
