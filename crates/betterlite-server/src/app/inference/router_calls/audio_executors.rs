pub(crate) mod handoff;
mod reply;

use std::sync::{Arc, OnceLock, Weak};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::generic_attempts::ExecutorCallbacks;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use betterlite_vertex::token_cache::CredentialCache;

use self::handoff::{Media, UploadHandoff};
use self::reply::{Answer, failure};
use super::error::RouterCallsError;
use super::{CallExecutors, RouterSeam, deployment_target};
use crate::api::audio_routes::calls::{AudioFailure, TranscriptionCallInput, text_field};
use crate::api::audio_routes::production::ProviderCall;
use crate::api::audio_routes::speech::speech_input;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterPortError;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::proxy_router::handle::RouterHandle;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

pub(crate) const SPEECH: &str = "aspeech";
pub(crate) const TRANSCRIPTION: &str = "atranscription";

pub(crate) struct AudioExecutor {
    state: Weak<ServerState>,
    pub(super) picker: Arc<ChatTarget>,
    cache: CacheStepSlot,
    mint: CredentialCache,
    metadata: AttemptMetadata,
    clock: Arc<dyn WrapperClock>,
    pub(crate) handoff: UploadHandoff,
}

pub(super) fn audio_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<(Arc<AudioExecutor>, CallExecutors), RouterCallsError> {
    let runtime = seam.runtime.ok_or(RouterPortError::MissingTokenLimits)?;
    let clock: Arc<dyn WrapperClock> = Arc::new(Runtime {
        start: Instant::now(),
    });
    let audio = Arc::new(AudioExecutor {
        state: Arc::downgrade(state),
        picker: deployment_target(state, seam),
        cache: Arc::default(),
        mint: vertex_credential_cache(state),
        metadata: router_metadata(state)?,
        clock: Arc::clone(&clock),
        handoff: UploadHandoff::default(),
    });
    let observed: Arc<dyn GenericCallExecutor> = Arc::new(ExecutorCallbacks {
        inner: Arc::<AudioExecutor>::clone(&audio),
        source: Arc::<RouterHandle>::clone(&seam.router),
        cooldowns: Arc::clone(&runtime.cooldowns),
        counters: Arc::clone(&runtime.counters),
        clock,
        leg: AttemptLeg::Async,
    });
    let entries = vec![
        (SPEECH.to_owned(), Arc::clone(&observed)),
        (TRANSCRIPTION.to_owned(), observed),
    ];
    Ok((audio, entries))
}

#[async_trait]
impl GenericCallExecutor for AudioExecutor {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let media = self.media(&request)?;
        if let Some(voice) = media.as_ref().and_then(|slot| slot.voice.as_ref()) {
            request.args.insert("voice".to_owned(), voice.clone());
        }
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| plain_error("the audio server stopped"))?;
        let deployment = self
            .picker
            .pick(&request.args)
            .map_err(|error| error.class)?;
        let provider = ProviderCall {
            index: startup_index(&state, &deployment, &request),
            executor: state.as_ref(),
            vertex_mint: &self.mint,
            cache: &self.cache,
            headers: OnceLock::new(),
        };
        let start = self.clock.now();
        let reply = invoke(&provider, &deployment, &request, media.as_deref())
            .await
            .map_err(|error| failure(error, provider.headers.get()))?;
        let times = CallTimes {
            start,
            end: self.clock.now(),
        };
        reply.finish(self, &request, times, media).await
    }
}

impl AudioExecutor {
    fn media(&self, request: &GenericRequest) -> Result<Option<Arc<Media>>, GenericError> {
        match request.call_type.as_str() {
            SPEECH => Ok(text_field(&request.args, "litellm_call_id")
                .and_then(|id| self.handoff.get(id))
                .filter(|held| held.upload.is_none())),
            TRANSCRIPTION => text_field(&request.args, "file")
                .and_then(|id| self.handoff.get(id))
                .filter(|media| media.upload.is_some())
                .map(Some)
                .ok_or_else(|| {
                    GenericError::from(plain_error("the transcription upload is missing"))
                }),
            other => Err(GenericError::UnknownCallType(other.to_owned())),
        }
    }
}

// ChatTarget honors the router's startup slot even when several rows share a model id.
fn startup_index(
    state: &ServerState,
    deployment: &ChatDeployment,
    request: &GenericRequest,
) -> Option<usize> {
    let rows = &state.executor.deployments;
    let Some(marker) = request.args.get("_betterlite_startup_index") else {
        return rows
            .iter()
            .position(|row| row.model_id == deployment.model_id);
    };
    let Json::Number(slot) = marker else {
        return None;
    };
    let index = usize::try_from(slot.as_u64()?).ok()?;
    (rows.get(index)?.model_id == deployment.model_id).then_some(index)
}

async fn invoke(
    provider: &ProviderCall<'_, ServerState>,
    deployment: &ChatDeployment,
    request: &GenericRequest,
    media: Option<&Media>,
) -> Result<Answer, AudioFailure> {
    if let Some(held) = media
        && let Some(upload) = &held.upload
    {
        let mut data = request.args.clone();
        // Preserve caller extras for the provider's parameter validation, without forwarding
        // the router's client, cache controls and deployment metadata as multipart fields.
        data.retain(|name, _| {
            name != "file"
                && (held.fields.contains(name)
                    || matches!(
                        name.as_str(),
                        "model"
                            | "api_key"
                            | "language"
                            | "prompt"
                            | "user"
                            | "response_format"
                            | "temperature"
                            | "timestamp_granularities"
                            | "drop_params"
                            | "include"
                    ))
        });
        let call = TranscriptionCallInput {
            model: &deployment.litellm_model,
            data: &data,
            upload,
        };
        let served = Box::pin(provider.transcription(deployment, call)).await?;
        Ok(Answer::Transcript(Box::new(served)))
    } else {
        let input = speech_input(&request.args)?;
        let served = Box::pin(provider.speech(deployment, input)).await?;
        Ok(Answer::Speech(served, provider.headers.get().cloned()))
    }
}
