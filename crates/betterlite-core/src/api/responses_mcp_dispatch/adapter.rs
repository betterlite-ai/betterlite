use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::response_input::ResponsesTool;
use thiserror::Error;

use crate::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use crate::api::responses_create::bridge::Created;
use crate::api::responses_create_call::aresponses;
use crate::api::responses_create_call::deps::{AsyncCreateDeps, SyncHandoff};
use crate::api::responses_create_call::error::AsyncCreateError;
use crate::api::responses_file_search_loop::ports::{FollowUpRequest, ResponsesFollowUp};
use crate::api::responses_json::json_value;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_routes::public_dispatch::PublicDecline;

use super::records::DispatchCall;

// B947's follow-up port over B932's aresponses: one provider call, then the logging state goes back
pub struct CreateFollowUp<'loans, Handoff> {
    pub deps: &'loans AsyncCreateDeps<'loans>,
    pub execution: &'loans Handoff,
    pub state: &'loans Mutex<Option<LoggingState>>,
    pub env: PrePostEnv<'loans>,
}

#[derive(Debug, Error)]
pub enum FollowUpError {
    #[error(transparent)]
    Create(#[from] AsyncCreateError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error("the follow-up Responses call could not be built: {0:?}")]
    CreateCall(PublicDecline),
    #[error("the follow-up Responses call returned an answer that is not a Responses response")]
    UnexpectedAnswer,
    #[error("the follow-up logging state lock was poisoned")]
    Logging,
    #[error("the follow-up logging state was already taken")]
    Consumed,
}

impl<Handoff> CreateFollowUp<'_, Handoff>
where
    Handoff: SyncHandoff<()>,
{
    async fn respond(&self, call: &DispatchCall) -> Result<ResponsesApiResponse, FollowUpError> {
        let create = call.create_call().map_err(FollowUpError::CreateCall)?;
        let Some(mut state) = self
            .state
            .lock()
            .map_err(|_poison| FollowUpError::Logging)?
            .take()
        else {
            return Err(FollowUpError::Consumed);
        };
        let outcome = {
            let mut log = LogContext {
                state: &mut state,
                env: &self.env,
            };
            aresponses(self.deps, self.execution, &create, (), &mut log).await
        };
        *self
            .state
            .lock()
            .map_err(|_poison| FollowUpError::Logging)? = Some(state);
        match outcome.map_err(FollowUpError::Create)? {
            Created::Responses(stamped) => Ok(stamped.response),
            Created::Raw(_) | Created::Live(_) | Created::Synthetic(_) | Created::Chat(_) => {
                Err(FollowUpError::UnexpectedAnswer)
            }
        }
    }
}

#[async_trait]
impl<Handoff> ResponsesFollowUp for CreateFollowUp<'_, Handoff>
where
    Handoff: SyncHandoff<()>,
{
    type Error = FollowUpError;

    async fn call(
        &self,
        request: FollowUpRequest<'_>,
    ) -> Result<ResponsesApiResponse, Self::Error> {
        let call = dispatch_call(&request)?;
        self.respond(&call).await
    }
}

// a follow-up request in the shape every GatewayCreate reads; both follow-up ports build it here
pub(crate) fn dispatch_call(
    request: &FollowUpRequest<'_>,
) -> Result<DispatchCall, ResponseRewriteError> {
    let tools = request.tools.map(converted_tools).transpose()?;
    let mut params = ParameterMap::new();
    for (name, value) in request.kwargs {
        params.insert(name.clone(), json_value(value));
    }
    Ok(DispatchCall {
        input: transcode(request.input)?,
        model: request.model.to_owned(),
        tools,
        previous_response_id: None,
        params,
    })
}

// the follow-up port carries tool JSON, and the create call takes the typed responses tools back
pub(super) fn converted_tools(found: &[Json]) -> Result<Vec<ResponsesTool>, ResponseRewriteError> {
    let mut converted: Vec<ResponsesTool> = Vec::with_capacity(found.len());
    for tool in found {
        converted.push(transcode(tool)?);
    }
    Ok(converted)
}
