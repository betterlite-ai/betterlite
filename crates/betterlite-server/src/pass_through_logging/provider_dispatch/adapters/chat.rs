use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::branch::ProviderBranch;
use super::super::error::ProviderLogError;
use super::super::handler::{ProviderLogHandler, ProviderLogOutcome};
use super::super::input::{PassThroughResponseBody, ProviderLogInput};
use super::super::shaping::body;
use super::super::shaping::convert::{self, ChatKwargs};
use super::Leaves;
use crate::pass_through_logging::base_passthrough_logging::{
    PassthroughChatInput, PassthroughOutcome, UpstreamChatReply,
};

// Cohere's logger gets the body as an object, the request body and the typed chat kwargs.
pub(crate) struct CohereAdapter {
    leaves: Arc<dyn Leaves>,
}

impl CohereAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for CohereAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            response,
            request_body,
            url_route,
            start_time,
            end_time,
            call_log,
            response_body,
            kwargs,
            ..
        } = input;
        let (parsed_body, request, split) = chat_parts(
            ProviderBranch::Cohere,
            response_body.as_ref(),
            request_body,
            &kwargs,
        )?;
        let outcome = self.leaves.cohere(PassthroughChatInput {
            upstream: UpstreamChatReply {
                status_code: response.status_code.as_u16(),
                body: body::body_bytes(&response.body),
            },
            response_body: &parsed_body,
            call_log,
            url_route,
            start_time,
            end_time,
            request_body: &request,
            kwargs: split.kwargs,
        })?;
        Ok(chat_outcome(outcome, split.remainder))
    }
}

// OpenAI's logger gets the same chat arguments as Cohere's.
pub(crate) struct OpenAiAdapter {
    leaves: Arc<dyn Leaves>,
}

impl OpenAiAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for OpenAiAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            response,
            request_body,
            url_route,
            start_time,
            end_time,
            call_log,
            response_body,
            kwargs,
            ..
        } = input;
        let (parsed_body, request, split) = chat_parts(
            ProviderBranch::OpenAi,
            response_body.as_ref(),
            request_body,
            &kwargs,
        )?;
        let outcome = self.leaves.openai(PassthroughChatInput {
            upstream: UpstreamChatReply {
                status_code: response.status_code.as_u16(),
                body: body::body_bytes(&response.body),
            },
            response_body: &parsed_body,
            call_log,
            url_route,
            start_time,
            end_time,
            request_body: &request,
            kwargs: split.kwargs,
        })?;
        Ok(chat_outcome(outcome, split.remainder))
    }
}

// The body and request body both arrive as objects, and the typed kwargs carry the request body for the end-user step.
fn chat_parts(
    branch: ProviderBranch,
    response_body: Option<&PassThroughResponseBody>,
    request_body: &JsonMap,
    kwargs: &PassThroughLoggingKwargs,
) -> Result<(JsonObject, JsonObject, ChatKwargs), ProviderLogError> {
    let parsed_body = body::object_body(response_body)
        .map_err(|source| ProviderLogError::handler(branch, source))?;
    let request = body::object_from_map(request_body)
        .map_err(|source| ProviderLogError::handler(branch, source))?;
    let split = convert::split_chat_kwargs(kwargs, request.clone());
    Ok((parsed_body, request, split))
}

// The leaf returns the typed kwargs; the caller's untouched entries go back on top of its output.
fn chat_outcome(outcome: PassthroughOutcome, remainder: JsonObject) -> ProviderLogOutcome {
    ProviderLogOutcome {
        result: outcome.result,
        kwargs: convert::join_chat_kwargs(outcome.kwargs, remainder),
    }
}
