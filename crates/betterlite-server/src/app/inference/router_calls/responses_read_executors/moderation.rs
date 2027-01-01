use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape as _;
use betterlite_core::operation::moderation::{ModerationFailure, route_error};
use betterlite_error::envelope::WireField;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::moderation_execution::{ModerationError, send};
use betterlite_openai::moderation_request::{ModerationInput, ModerationRequest};
use betterlite_sdk::call_wrapper::ports::WrapperClock as _;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::{Answered, ExecutorParts, failed};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::responses_read_routes::processor::calls::ProviderCallFailure;
use crate::app::inference::attempt_logging::own_call::{OwnCallLoggingSlot, OwnRoute};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::state::ServerState;

// router.py's amoderation = factory_function(litellm.amoderation, call_type="moderation")
const MODERATION: &str = "moderation";

// litellm.amoderation's OpenAI call on the deployment the router served
struct ModerationExecutor {
    executor: Arc<ChatExecutor>,
    parts: Arc<ExecutorParts>,
    server: Weak<ServerState>,
    own: OwnCallLoggingSlot,
}

pub(super) fn executor(
    state: &Arc<ServerState>,
    parts: Arc<ExecutorParts>,
) -> (String, Arc<dyn GenericCallExecutor>) {
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(ModerationExecutor {
        executor: Arc::clone(&state.executor),
        parts,
        server: Arc::downgrade(state),
        own: OwnCallLoggingSlot::default(),
    });
    (MODERATION.to_owned(), executor)
}

#[async_trait]
impl GenericCallExecutor for ModerationExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.parts.runtime.now();
        // the moderation handler hands route_request no logging object, so litellm.amoderation's @client builds one before it reads the deployment
        let opened = self
            .own
            .open_unhanded(&self.server, &request, OwnRoute::Moderation, start);
        let own = opened.await?;
        let sent = self.send(&request, start).await;
        let end = self.parts.runtime.now();
        match (sent, own) {
            (Ok(served), Some((call, state))) => {
                if let GenericOutcome::Json(body) = &served {
                    let handle = OwnCallLogging::handle(state);
                    call.logging
                        .served(&handle, SuccessResult::Typed(body.clone()), end);
                }
                Ok(served)
            }
            (Err(error), Some((call, state))) => {
                Box::pin(call.failed_call(state, &error, end)).await;
                Err(error)
            }
            (answer, None) => answer,
        }
    }
}

impl ModerationExecutor {
    async fn send(
        &self,
        request: &GenericRequest,
        start: DateTime<FixedOffset>,
    ) -> Result<GenericOutcome, GenericError> {
        let args = &request.args;
        let deployment = self.parts.deployment(args)?;
        let input: ModerationInput = converted(args.get("input")).map_err(GenericError::from)?;
        let model = args.get("model").and_then(Json::optional_str);
        // openai_client.moderations.create(input=input, model=model) sends no other field
        let moderation = ModerationRequest {
            model: model.map(str::to_owned),
            input,
            passthrough: IndexMap::new(),
        };
        let outcome = send(&self.executor, &deployment, &moderation)
            .await
            .map_err(|error| {
                // the openai exception keeps the provider's response headers for the failure hooks
                let headers = if let ModerationError::Provider { response } = &error {
                    Some(Box::new(ResponseHeaders::from(&response.headers)))
                } else {
                    None
                };
                let failure = route_error(&error, &self.executor.redactor);
                failed(ProviderCallFailure::api(
                    ProviderFailure::from(failure),
                    headers,
                ))
            })?;
        let answer = Answered {
            request,
            deployment: &deployment,
            body: converted(&outcome.response).map_err(GenericError::from)?,
            additional_headers: AdditionalHeaders::new(),
            start,
        };
        Ok(self.parts.answered(answer).await)
    }
}

impl From<ModerationFailure> for ProviderFailure {
    fn from(failure: ModerationFailure) -> Self {
        Self {
            message: failure.message,
            status: failure.status,
            error_type: failure.error_type.map_or(WireField::Null, WireField::Text),
            param: failure.param.map_or(WireField::Null, WireField::Text),
            code: failure.code.map_or(WireField::Null, WireField::Text),
        }
    }
}
