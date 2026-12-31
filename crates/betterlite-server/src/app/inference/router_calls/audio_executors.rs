pub(super) mod clients;
pub(crate) mod handoff;
mod reply;

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::provider::Provider;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::generic_attempts::ExecutorCallbacks;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use betterlite_vertex::token_cache::CredentialCache;
use uuid::Uuid;

use self::handoff::UploadHandoff;
use self::reply::{Answer, failure};
use super::error::RouterCallsError;
use super::{CallExecutors, RouterSeam, deployment_target};
use crate::api::audio_routes::calls::{TranscriptionCallInput, text_field};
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

pub(crate) const MEDIA_KEY: &str = "_litellm_audio_key";
pub(crate) const SPEECH: &str = "aspeech";
pub(crate) const TRANSCRIPTION: &str = "atranscription";

pub(crate) struct AudioExecutor {
    state: Weak<ServerState>,
    pub(super) picker: Arc<ChatTarget>,
    limit: usize,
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
        limit: seam.calls.executor.client.limits.body_bytes,
        cache: Arc::default(),
        mint: vertex_credential_cache(state),
        metadata: router_metadata(state)?,
        clock: Arc::clone(&clock),
        handoff: UploadHandoff {
            identify: Uuid::new_v4,
            entries: Mutex::default(),
        },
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
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| plain_error("the audio server stopped"))?;
        let (deployment, shared_base) = self.resolve(&mut request)?;
        let provider = ProviderCall {
            index: startup_index(&state, &deployment, &request),
            shared_base,
            executor: state.as_ref(),
            vertex_mint: &self.mint,
            cache: &self.cache,
            headers: OnceLock::new(),
        };
        let start = self.clock.now();
        let reply = self.invoke(&provider, deployment, &mut request).await?;
        let times = CallTimes {
            start,
            end: self.clock.now(),
        };
        reply.finish(self, &request, times).await
    }
}

impl AudioExecutor {
    fn resolve(
        &self,
        request: &mut GenericRequest,
    ) -> Result<(ChatDeployment, bool), GenericError> {
        let args = &mut request.args;
        let pick = |params: &RequestMap| self.picker.pick(params).map_err(|error| error.class);
        let deployment = pick(args)?;
        // The router removes caller URLs before merging the selected row's parameters.
        let shared = text_field(args, "api_base").is_some_and(|base| !base.is_empty())
            && !deployment.api_base.is_empty();
        if request.call_type == SPEECH
            && let Some(Json::Object(fields)) = args.shift_remove(clients::OVERRIDES)
        {
            let switch = text_field(&fields, "custom_llm_provider")
                .filter(|name| !name.is_empty() && *name != Provider::slug(&deployment));
            if !shared && switch.is_some() {
                args.shift_remove("api_key");
                args.shift_remove("extra_headers");
            }
            // Native adapters dispatch on the qualified deployment model, outside SpeechDispatch.
            let native = switch
                .filter(|name| matches!(*name, "mistral" | "vertex_ai" | "openai"))
                .map(|name| Json::Text(format!("{name}/{}", deployment.litellm_model)));
            args.extend(fields);
            if let Some(model) = native {
                args.insert("model".to_owned(), model);
                args.insert("_betterlite_startup_index".to_owned(), Json::Null);
                return Ok((pick(args)?, shared));
            }
        }
        Ok((deployment, shared))
    }

    async fn invoke(
        &self,
        provider: &ProviderCall<'_, ServerState>,
        mut deployment: ChatDeployment,
        request: &mut GenericRequest,
    ) -> Result<Answer, GenericError> {
        let lookup =
            |field: &str| text_field(&request.args, field).and_then(|id| self.handoff.get(id));
        let failed = |error| failure(error, provider.headers.get(), &deployment.provider);
        match request.call_type.as_str() {
            SPEECH => {
                let media = lookup(MEDIA_KEY).filter(|slot| slot.upload.is_none());
                if let Some(voice) = media.as_ref().and_then(|held| held.voice.as_ref())
                    && request.args.get("voice") == request.args.get(MEDIA_KEY)
                {
                    request.args.insert("voice".to_owned(), voice.clone());
                }
                let mut input = speech_input(&request.args).map_err(failed)?;
                input.api_key = input.api_key.or_else(|| media.as_ref()?.api_key.clone());
                if input.api_key.is_some() {
                    deployment.api_key.clone_from(&input.api_key);
                }
                let served = Box::pin(provider.speech(&deployment, input))
                    .await
                    .map_err(failed)?;
                let headers = provider.headers.get().cloned();
                Ok(Answer::Speech(served, headers, media))
            }
            TRANSCRIPTION => {
                let missing = || plain_error("the transcription upload is missing");
                let slot = lookup("file").ok_or_else(missing)?;
                let upload = slot.upload.as_ref().ok_or_else(missing)?;
                let data = slot.transcription_args(&request.args);
                let call = TranscriptionCallInput {
                    model: &deployment.litellm_model,
                    data: &data,
                    upload,
                };
                let served = Box::pin(provider.transcription(&deployment, call))
                    .await
                    .map_err(failed)?;
                Ok(Answer::Transcript(Box::new(served), slot))
            }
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
