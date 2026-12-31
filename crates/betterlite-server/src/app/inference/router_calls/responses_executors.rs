use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_observations::headers::ATTEMPTED_FALLBACKS_HEADER;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater as _};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer as Outcome, Executor, Responses};
use betterlite_sdk::router_completion::types::AttemptScope;
use chrono::{DateTime, Utc};
use opentelemetry::Context;

use super::{CallExecutors, RouterCallsError};
use crate::api::responses_routes::attempt::{self, Answer};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg, record_attempt};
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

// The table binds only JSON arguments. Restore the handles before pre-call checks and retries.
pub(super) struct BoundResponses(pub(super) Arc<dyn Responses>);

#[async_trait]
impl Responses for BoundResponses {
    async fn responses(&self, mut request: GenericRequest, executor: Executor) -> Outcome {
        if let Some(scope) = Context::current().get::<AttemptScope>() {
            request.logging.clone_from(&scope.logging);
            request.caller.clone_from(&scope.caller);
        }
        self.0.responses(request, executor).await
    }
}

struct Create {
    server: Weak<ServerState>,
    target: ChatTarget,
    metadata: AttemptMetadata,
    clock: fn() -> DateTime<Utc>,
}

pub(super) fn responses_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    clock: fn() -> DateTime<Utc>,
) -> Result<CallExecutors, RouterCallsError> {
    let rows = RowInputs::new(
        seam.config,
        state.shared.environment.clone(),
        Arc::clone(&seam.calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    );
    let executor = Create {
        server: Arc::downgrade(state),
        target: ChatTarget {
            client: Arc::new(Client::over_calls(state, Arc::clone(&seam.calls))),
            rows: Arc::new(rows),
            leg: Leg::Async,
        },
        metadata: router_metadata(state)?,
        clock,
    };
    Ok(vec![(CALL_TYPE.to_owned(), Arc::new(executor))])
}

#[async_trait]
impl GenericCallExecutor for Create {
    async fn call(&self, request: GenericRequest) -> Outcome {
        let start = (self.clock)().fixed_offset();
        let Some(server) = self.server.upgrade() else {
            return Err(GenericError::from(plain_error("Responses server stopped")));
        };
        let args = &request.args;
        if let Some(handle) = &request.logging {
            record_attempt(handle, args).map_err(|error| error.class)?;
        }
        let deployment = self.target.pick(args).map_err(|error| error.class)?;
        let model = deployment.litellm_model.clone();
        let (answer, mut hidden) = Box::pin(attempt::create(server, deployment, &request)).await?;
        let end = (self.clock)().fixed_offset();
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: CALL_TYPE,
            model: Some(&model),
            request: args,
            times: CallTimes { start, end },
            answer: match &answer {
                Answer::Body(body) => Some(body),
                Answer::Events(_) => None,
            },
        };
        self.metadata.update(Some(&mut hidden), update).await;
        Ok(match answer {
            Answer::Body(Json::Object(mut body)) => {
                body.insert("_hidden_params".to_owned(), Json::Object(hidden));
                GenericOutcome::Json(Json::Object(body))
            }
            Answer::Body(body) => GenericOutcome::Json(body),
            Answer::Events(mut stream) => {
                // The fallback walk annotates a marker in place of its live stream.
                if let Some(count @ Json::Number(_)) = args.get("fallback_depth")
                    && let Some(Json::Object(headers)) = hidden.get_mut("additional_headers")
                {
                    headers.insert(ATTEMPTED_FALLBACKS_HEADER.to_owned(), count.clone());
                }
                stream.hidden = hidden;
                GenericOutcome::Stream(stream)
            }
        })
    }
}
