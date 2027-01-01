use std::mem;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater as _};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::Answer as Outcome;
use chrono::{DateTime, Utc};

use super::{CallExecutors, RouterCallsError};
use crate::api::responses_routes::attempt::{self, Answer};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::default_keys::{AttemptCall, attempt_deployment};
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::state::ServerState;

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
    let executor = Create {
        server: Arc::downgrade(state),
        target: ChatTarget::new(state, seam.config, &seam.calls),
        metadata: router_metadata(state)?,
        clock,
    };
    Ok(vec![(CALL_TYPE.to_owned(), Arc::new(executor))])
}

impl Create {
    // Direct::dispatch drops model_info, and the route's direct branch keeps its startup deployment
    async fn attempt_row(&self, request: &mut GenericRequest) -> Result<ChatDeployment, CallError> {
        if model_info_id(&request.args).is_none() {
            return self.target.pick(&request.args);
        }
        let args = mem::take(&mut request.args);
        let (ready, arguments) =
            attempt_deployment(&self.target, args, AttemptCall::Responses).await?;
        request.args = arguments;
        ready.pick(&request.args)
    }
}

#[async_trait]
impl GenericCallExecutor for Create {
    async fn call(&self, mut request: GenericRequest) -> Outcome {
        let start = (self.clock)().fixed_offset();
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| plain_error("Responses server stopped"))?;
        let deployment = self
            .attempt_row(&mut request)
            .await
            .map_err(|error| error.class)?;
        let args = &request.args;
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
                stream.hidden = hidden;
                GenericOutcome::Stream(stream)
            }
        })
    }
}
