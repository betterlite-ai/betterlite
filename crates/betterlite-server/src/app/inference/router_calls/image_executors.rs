use betterlite_error::dispatch::{DispatchInput, dispatch};
use std::mem;
use std::sync::{Arc, PoisonError};
use std::time::{Instant, SystemTime};
use uuid::Uuid;

use crate::api::image_routes::transport::{Recorded, RecordingClient};
use crate::proxy_router::handle::RouterHandle;
use async_trait::async_trait;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::error::message::set_class_message;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::call_helpers::response_metadata::RESPONSE_MS;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_router_ports::router_caches::Callbacks;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use serde_json::Number;

use super::upload_handoff::UploadHandoff;
use super::{CallExecutors, RouterCallsError};
use crate::api::image_routes::ImageCalls;
use crate::api::image_routes::edit::Uploads;
use crate::api::image_routes::operations::GenerationSetup;
use crate::api::image_routes::provider::{EDIT, GENERATE, ImageProvider};
use crate::api::rerank_routes::direct::environment;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::failure_logging::{FailureExit, call_exception};
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg, record_attempt};
use crate::app::inference::router_completion::{RouterPortError, RouterSeam};
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

pub struct ImageExecutor {
    pub(crate) uploads: UploadHandoff<Uploads>,
    pub(crate) failure: FailureExit,
    pub(crate) picker: ChatTarget,
    pub(crate) metadata: AttemptMetadata,
    pub(crate) clock: Arc<dyn WrapperClock>,
    pub(crate) provider: ImageProvider,
}

pub(super) fn image_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<(Arc<ImageExecutor>, CallExecutors), RouterCallsError> {
    let runtime = seam.runtime.ok_or(RouterPortError::MissingTokenLimits)?;
    let rows = RowInputs::new(
        seam.config,
        state.shared.environment.clone(),
        Arc::clone(&seam.calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    );
    let clock: Arc<dyn WrapperClock> = Arc::new(Runtime {
        start: Instant::now(),
    });
    let images = Arc::new(ImageExecutor {
        picker: ChatTarget {
            client: Arc::new(Client::over_calls(state, Arc::clone(&seam.calls))),
            rows: Arc::new(rows),
            leg: Leg::Async,
        },
        metadata: router_metadata(state)?,
        clock: Arc::clone(&clock),
        failure: FailureExit::for_server(state)
            .map_err(|error| RouterPortError::Logging(Box::new(error)))?,
        provider: provider(state, seam),
        uploads: UploadHandoff::default(),
    });
    // Generation has no request logging object to drive the router's deployment callbacks.
    let generation = Callbacks {
        inner: Arc::clone(&images),
        source: Arc::<RouterHandle>::clone(&seam.router),
        cooldowns: Arc::clone(&runtime.cooldowns),
        counters: Arc::clone(&runtime.counters),
        clock,
        leg: AttemptLeg::Async,
    };
    let entries: CallExecutors = vec![
        (GENERATE.to_owned(), Arc::new(generation)),
        (EDIT.to_owned(), Arc::<ImageExecutor>::clone(&images)),
    ];
    Ok((images, entries))
}

fn provider(state: &Arc<ServerState>, seam: &RouterSeam<'_>) -> ImageProvider {
    let config = seam.config;
    let variables = environment(state);
    let executor = &seam.calls.executor;
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    ImageProvider {
        calls: Arc::new(ImageCalls {
            executor: Arc::clone(executor),
            generation: GenerationSetup::new(
                config,
                variables,
                state.shared.live_secrets.clone(),
                state.shared.aws_credentials.clone(),
            ),
        }),
        dispatch: Arc::new(dispatch),
        server: Arc::downgrade(state),
        now: SystemTime::now,
        id: Uuid::new_v4,
    }
}

#[async_trait]
impl GenericCallExecutor for ImageExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.run(&self.provider, request).await
    }
}

struct Attempt<'call> {
    request: &'call GenericRequest,
    deployment: &'call ChatDeployment,
    times: CallTimes,
    recorded: Recorded,
}

impl ImageExecutor {
    pub(crate) async fn run(
        &self,
        provider: &ImageProvider,
        request: GenericRequest,
    ) -> Result<GenericOutcome, GenericError> {
        let deployment = self
            .picker
            .pick(&request.args)
            .map_err(|error| GenericError::from(error.class))?;
        if let Some(handle) = &request.logging {
            record_attempt(handle, &request.args)
                .map_err(|error| GenericError::from(error.class))?;
        }
        let files = if request.call_type == EDIT {
            let Some(Json::Text(key)) = request.args.get("file") else {
                let error = plain_error("missing upload key for image edit");
                return Err(GenericError::from(error));
            };
            Some(self.uploads.get(key)?)
        } else {
            None
        };
        let client = RecordingClient::from(provider.calls.as_ref());
        let record = Arc::clone(&client.record);
        let start = self.clock.now();
        let call = provider.send(&deployment, &request.args, files.as_deref(), client);
        let reply = Box::pin(call).await;
        let attempt = Attempt {
            deployment: &deployment,
            request: &request,
            times: CallTimes {
                start,
                end: self.clock.now(),
            },
            recorded: mem::take(&mut *record.lock().unwrap_or_else(PoisonError::into_inner)),
        };
        match reply {
            Ok(body) => self.answer(body, attempt).await,
            Err(error) => Err(self.failed(attempt, error).await),
        }
    }

    async fn failed(&self, attempt: Attempt<'_>, error: ImageRouteFailure) -> GenericError {
        if let Some(handle) = &attempt.request.logging {
            let mut exception = call_exception(&error.message, Some(error.status), &[]);
            exception.litellm_response_headers = attempt
                .recorded
                .headers
                .as_ref()
                .map(|value| value.0.clone());
            let report = FailureReport {
                exception: Arc::new(exception),
                traceback: String::new(),
                start_time: Some(attempt.times.start),
                end_time: Some(attempt.times.end),
            };
            Box::pin(self.failure.log_call(&handle.state, report)).await;
        }
        let recorded = attempt.recorded;
        let model = &attempt.deployment.litellm_model;
        let redactor = &self.provider.calls.executor.redactor;
        let class = if let Some(mut raw) = recorded.openai {
            raw.model.clone_from(model);
            dispatch(&DispatchInput::Raw(raw), redactor)
        } else if let Some(class) = recorded
            .class
            .filter(|class| class.metadata().status_code == error.status)
        {
            class
        } else {
            let raw = provider_failure(error.status, &error.message, model, "image", "Exception");
            let mut local = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
            set_class_message(&mut local, error.message);
            local
        };
        let failure = GenericError::from(class);
        match recorded.headers {
            Some(received) => failure.with_response_headers(received),
            None => failure,
        }
    }

    async fn answer(
        &self,
        mut body: Json,
        attempt: Attempt<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        let deployment = attempt.deployment;
        let request = attempt.request;
        let times = attempt.times;
        let Json::Object(fields) = &mut body else {
            return Err(GenericError::from(plain_error(
                "the image provider returned no object",
            )));
        };
        let mut hidden = RequestMap::new();
        let mut extra = attempt
            .recorded
            .headers
            .as_ref()
            .map(|received| process_response_headers(HeaderSource::Upstream(&received.0)))
            .unwrap_or_default();
        extra.extend(attempt.recorded.additional);
        if let Some(Json::Number(cost)) = extra.get(RESPONSE_COST_HEADER) {
            hidden.insert("response_cost".to_owned(), Json::Number(cost.clone()));
        }
        hidden.insert("additional_headers".to_owned(), Json::Object(extra));
        let duration = times
            .end
            .signed_duration_since(times.start)
            .num_milliseconds();
        hidden.insert(RESPONSE_MS.to_owned(), Json::Number(Number::from(duration)));
        let model_id = Json::Text(deployment.model_id.clone());
        let base = Json::Text(deployment.api_base.clone());
        hidden.insert("model_id".to_owned(), model_id);
        hidden.insert("api_base".to_owned(), base);
        fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: Some(&deployment.litellm_model),
            request: &request.args,
            times,
            answer: None,
        };
        update_answer(&self.metadata, &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}
