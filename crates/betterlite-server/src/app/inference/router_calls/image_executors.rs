use std::mem;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::dispatch::{DispatchInput, dispatch};
use betterlite_error::error::message::set_class_message;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::upload_handoff::UploadHandoff;
use super::{CallExecutors, RouterCallsError};
use crate::api::image_routes::ImageCalls;
use crate::api::image_routes::edit::Uploads;
use crate::api::image_routes::operations::GenerationSetup;
use crate::api::image_routes::provider::{EDIT, GENERATE, ImageProvider};
use crate::api::image_routes::transport::{Recorded, RecordingClient};
use crate::api::rerank_routes::direct::environment;
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::attempt_logging::own_call::{OwnCall, OwnCallLoggingSlot, OwnRoute};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::state::ServerState;

pub(crate) struct ImageExecutor {
    pub(crate) uploads: UploadHandoff<Uploads>,
    pub(crate) attempts: Arc<AttemptLogging>,
    picker: Arc<ChatTarget>,
    pub(crate) metadata: AttemptMetadata,
    pub(crate) clock: Arc<dyn WrapperClock>,
    pub(crate) provider: ImageProvider,
    own: OwnCallLoggingSlot,
}

pub(super) fn image_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    attempts: &Arc<AttemptLogging>,
    picker: Arc<ChatTarget>,
) -> Result<(Arc<ImageExecutor>, CallExecutors), RouterCallsError> {
    let clock: Arc<dyn WrapperClock> = Arc::new(Runtime {
        start: Instant::now(),
    });
    let images = Arc::new(ImageExecutor {
        uploads: UploadHandoff::default(),
        attempts: Arc::clone(attempts),
        picker,
        metadata: router_metadata(state)?,
        clock,
        provider: provider(state, seam),
        own: OwnCallLoggingSlot::default(),
    });
    let entries: CallExecutors = vec![
        (GENERATE.to_owned(), Arc::<ImageExecutor>::clone(&images)),
        (EDIT.to_owned(), Arc::<ImageExecutor>::clone(&images)),
    ];
    Ok((images, entries))
}

fn provider(state: &Arc<ServerState>, seam: &RouterSeam<'_>) -> ImageProvider {
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    ImageProvider {
        calls: Arc::new(ImageCalls {
            executor: Arc::clone(&seam.calls.executor),
            generation: GenerationSetup::new(
                seam.config,
                environment(state),
                state.shared.live_secrets.clone(),
                state.shared.aws_credentials.clone(),
            ),
        }),
        dispatch: Arc::new(dispatch),
        server: Arc::downgrade(state),
    }
}

#[async_trait]
impl GenericCallExecutor for ImageExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.run(&request, None).await
    }
}

struct Attempt<'call> {
    request: &'call GenericRequest,
    deployment: &'call ChatDeployment,
    times: CallTimes,
    recorded: Recorded,
    own: Option<(OwnCall, LoggingState)>,
}

impl ImageExecutor {
    fn edit_files(&self, request: &GenericRequest) -> Result<Option<Arc<Uploads>>, GenericError> {
        if request.call_type != EDIT {
            return Ok(None);
        }
        let Some(Json::Text(key)) = request.args.get("file") else {
            return Err(GenericError::from(plain_error(
                "missing upload key for image edit",
            )));
        };
        self.uploads.get(key).map(Some)
    }

    async fn select(
        &self,
        request: &GenericRequest,
        direct_logging: Option<&LoggingHandle>,
    ) -> Result<(ChatDeployment, Option<(OwnCall, LoggingState)>), GenericError> {
        let call_type = Some(request.call_type.as_str());
        let stamped = direct_logging
            .map(|handle| self.attempts.stamp(handle, &request.args, call_type))
            .transpose()
            .map_err(|error| GenericError::from(error.class))?;
        let own = if request.call_type == GENERATE {
            let (server, entered) = (&self.provider.server, self.clock.now());
            let opened =
                self.own
                    .open_unhanded(server, request, OwnRoute::ImageGeneration, entered);
            opened.await?
        } else {
            None
        };
        let deployment = match self.picker.pick(&request.args) {
            Ok(picked) => picked,
            Err(error) => {
                if let (Some(handle), Some(started)) = (direct_logging, stamped) {
                    let failed = self.attempts.failed(handle, &error.class, None, started);
                    Box::pin(failed).await;
                }
                if let Some((call, state)) = own {
                    let (handle, ended) = (OwnCallLogging::handle(state), self.clock.now());
                    Box::pin(call.failed(handle, &error.class, None, ended)).await;
                }
                return Err(GenericError::from(error.class));
            }
        };
        Ok((deployment, own))
    }

    pub(crate) async fn run(
        &self,
        request: &GenericRequest,
        direct: Option<&ImageProvider>,
    ) -> Result<GenericOutcome, GenericError> {
        // Routed calls already run inside the router's attempt logging wrapper; a direct one is litellm.aimage_edit's own @client step.
        let direct_logging = direct.and(request.logging.as_ref());
        let (deployment, own) = self.select(request, direct_logging).await?;
        let files = self.edit_files(request)?;
        let provider = direct.unwrap_or(&self.provider);
        let client = recording_client(provider, request);
        let record = Arc::clone(&client.record);
        let start = self.clock.now();
        let call = provider.send(&deployment, &request.args, files.as_deref(), client);
        let reply = Box::pin(call).await;
        let end = self.clock.now();
        let attempt = Attempt {
            request,
            deployment: &deployment,
            times: CallTimes { start, end },
            recorded: mem::take(&mut *record.lock().unwrap_or_else(PoisonError::into_inner)),
            own,
        };
        match reply {
            Ok(body) => self.answer(body, attempt, direct.is_none()).await,
            Err(error) => Err(self.failed(attempt, error, direct_logging).await),
        }
    }

    async fn failed(
        &self,
        attempt: Attempt<'_>,
        error: ImageRouteFailure,
        direct_logging: Option<&LoggingHandle>,
    ) -> GenericError {
        let recorded = attempt.recorded;
        let model = &attempt.deployment.litellm_model;
        let redactor = &self.provider.calls.executor.redactor;
        let class = if let Some(mut raw) = recorded.raw {
            raw.model.clone_from(model);
            dispatch(&DispatchInput::Raw(raw), redactor)
        } else if let Some(class) = recorded.class {
            class
        } else {
            let raw = provider_failure(error.status, &error.message, model, "image", "Exception");
            let mut local = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
            set_class_message(&mut local, error.message);
            local
        };
        if let Some(handle) = direct_logging {
            let headers = recorded.headers.as_ref();
            let failed = self
                .attempts
                .failed(handle, &class, headers, attempt.times.start);
            Box::pin(failed).await;
        }
        if let Some((own, state)) = attempt.own {
            let headers = recorded.headers.as_ref();
            let handle = OwnCallLogging::handle(state);
            Box::pin(own.failed(handle, &class, headers, attempt.times.end)).await;
        }
        let failure = GenericError::from(class);
        match recorded.headers {
            Some(received) => failure.with_response_headers(received),
            None => failure,
        }
    }

    async fn answer(
        &self,
        mut body: Json,
        mut attempt: Attempt<'_>,
        routed: bool,
    ) -> Result<GenericOutcome, GenericError> {
        let deployment = attempt.deployment;
        let request = attempt.request;
        if routed && request.call_type == EDIT {
            attempt.recorded.edit_headers(deployment);
        }
        let mut hidden = attempt
            .recorded
            .image_metadata(&self.provider, deployment, &body, &request.call_type)
            .await;
        let Json::Object(fields) = &mut body else {
            return Err(GenericError::from(plain_error(
                "the image provider returned no object",
            )));
        };
        if let Some(id) = model_info_id(&request.args) {
            hidden.insert("model_id".to_owned(), Json::Text(id.to_owned()));
        }
        let base = Json::Text(deployment.api_base.clone());
        hidden.insert("api_base".to_owned(), base);
        fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: Some(&deployment.litellm_model),
            request: &request.args,
            // Image adapters don't record llm_api_duration_ms. The attempt window supplies only total response time.
            times: attempt.times,
            answer: None,
        };
        update_answer(&self.metadata, &mut body, update).await;
        if let Some((own, state)) = attempt.own {
            let handle = OwnCallLogging::handle(state);
            own.logging.served(
                &handle,
                SuccessResult::Typed(body.clone()),
                attempt.times.end,
            );
        }
        Ok(GenericOutcome::Json(body))
    }
}

fn recording_client(provider: &ImageProvider, request: &GenericRequest) -> RecordingClient {
    let mut client = RecordingClient::from(provider.calls.as_ref());
    client.logging.clone_from(&request.logging);
    // image_edit logs the litellm_call_id and model_info of the router's kwargs, which provider defaults may filter out
    let logged = ["litellm_call_id", "model_info"]
        .into_iter()
        .filter_map(|name| {
            let value = request
                .args
                .get(name)
                .filter(|found| !matches!(found, Json::Null))?;
            Some((name.to_owned(), value.clone()))
        });
    client.logged_kwargs.extend(logged);
    if let Some(handle) = &request.logging
        && !client.logged_kwargs.contains_key("litellm_call_id")
    {
        let held = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        let id = Json::Text(held.litellm_call_id.clone());
        client
            .logged_kwargs
            .insert("litellm_call_id".to_owned(), id);
    }
    client
}
