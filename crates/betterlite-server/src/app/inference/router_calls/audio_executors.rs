pub(super) mod clients;
pub(crate) mod handoff;
mod reply;

use std::slice;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;
use tokio::sync::OnceCell;

use async_trait::async_trait;
use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use betterlite_vertex::token_cache::CredentialCache;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use uuid::Uuid;

use self::handoff::{Media, UploadHandoff};
use self::reply::{Answer, failure};
use super::error::RouterCallsError;
use super::{CallExecutors, RouterSeam};
use crate::api::audio_routes::calls::{AudioCallType, TranscriptionCallInput, text_field};
use crate::api::audio_routes::production::ProviderCall;
use crate::api::audio_routes::speech::speech_input;
use crate::app::inference::attempt_logging::own_call::{OwnCall, OwnCallLoggingSlot, OwnRoute};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::server::chat_setup::vertex_embedding::{apply_pins, vertex_credential_cache};
use crate::state::ServerState;

pub(crate) const MEDIA_KEY: &str = "_litellm_audio_key";
pub(crate) const SPEECH: &str = "aspeech";
pub(crate) const TRANSCRIPTION: &str = "atranscription";

pub(crate) struct AudioExecutor {
    state: Weak<ServerState>,
    picker: Arc<ChatTarget>,
    limit: usize,
    cache: CacheStepSlot,
    pub(super) mint: CredentialCache,
    metadata: AttemptMetadata,
    clock: Arc<dyn WrapperClock>,
    pub(crate) handoff: UploadHandoff,
    own: OwnCallLoggingSlot,
}

pub(super) fn audio_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    picker: Arc<ChatTarget>,
) -> Result<(Arc<AudioExecutor>, CallExecutors), RouterCallsError> {
    let audio = Arc::new(AudioExecutor {
        state: Arc::downgrade(state),
        picker,
        limit: seam.calls.executor.client.limits.body_bytes,
        cache: Arc::default(),
        mint: vertex_credential_cache(state),
        metadata: router_metadata(state)?,
        clock: Arc::new(Runtime {
            start: Instant::now(),
        }),
        handoff: UploadHandoff {
            identify: Uuid::new_v4,
            entries: Mutex::default(),
        },
        own: OwnCallLoggingSlot::default(),
    });
    // each call's own logging object drives the router's deployment callbacks
    let observed: Arc<dyn GenericCallExecutor> = Arc::<AudioExecutor>::clone(&audio);
    let entries = vec![
        (SPEECH.to_owned(), Arc::clone(&observed)),
        (TRANSCRIPTION.to_owned(), observed),
    ];
    Ok((audio, entries))
}

#[async_trait]
impl GenericCallExecutor for AudioExecutor {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        let server = self
            .state
            .upgrade()
            .ok_or_else(|| plain_error("the audio server stopped"))?;
        let call_type = match request.call_type.as_str() {
            SPEECH => AudioCallType::Speech,
            TRANSCRIPTION => AudioCallType::Transcription,
            other => return Err(GenericError::UnknownCallType(other.to_owned())),
        };
        let set_up = self.setup(&server, &mut request, call_type, start);
        let (picked, exits, logging) = set_up.await?;
        let slot = Mutex::new(logging);
        let invoked = self.attempt(&server, picked, &slot, call_type, &mut request);
        let answered = invoked.await;
        let written = slot.into_inner().unwrap_or_else(PoisonError::into_inner);
        let times = CallTimes {
            start,
            end: self.clock.now(),
        };
        match answered {
            Ok(reply) => {
                let own = exits.map(|call| (call, OwnCallLogging::handle(written)));
                reply.finish(self, &request, times, own).await
            }
            Err(error) => {
                if let Some(call) = exits {
                    Box::pin(call.failed_call(written, &error, times.end)).await;
                }
                Err(error)
            }
        }
    }
}

impl AudioExecutor {
    // function_setup builds the call's own object before the router picks, so a pick that fails logs on it
    async fn setup(
        &self,
        server: &ServerState,
        request: &mut GenericRequest,
        call_type: AudioCallType,
        start: DateTime<FixedOffset>,
    ) -> Result<((ChatDeployment, bool), Option<OwnCall>, LoggingState), GenericError> {
        let route = match call_type {
            AudioCallType::Speech => OwnRoute::Speech,
            AudioCallType::Transcription => OwnRoute::Transcription,
        };
        if route == OwnRoute::Transcription && request.logging.is_none() {
            self.handoff.stamp_checksum(&mut request.args);
        }
        let opening = self.own.open_unhanded(&self.state, request, route, start);
        let opened = opening.await?;
        let picked = match self.resolve(request, call_type) {
            Ok(resolved) => resolved,
            Err(error) => {
                if let Some((call, state)) = opened {
                    Box::pin(call.failed_call(state, &error, self.clock.now())).await;
                }
                return Err(error);
            }
        };
        let (exits, logging) = match opened {
            Some((call, state)) => (Some(call), state),
            // the caller's logging object logs this attempt, so the handlers write onto a state nothing logs
            None => {
                let redactor = &server.executor.redactor;
                let model = &picked.0.litellm_model;
                let blank =
                    logging_state(redactor, &request.call_type, model, "", &IndexMap::new());
                let unlogged = blank.map_err(|error| plain_error(&error.to_string()))?;
                (None, unlogged)
            }
        };
        Ok((picked, exits, logging))
    }

    async fn attempt(
        &self,
        state: &ServerState,
        picked: (ChatDeployment, bool),
        logging: &Mutex<LoggingState>,
        call_type: AudioCallType,
        request: &mut GenericRequest,
    ) -> Result<Answer, GenericError> {
        let (deployment, shared_base) = picked;
        let provider = ProviderCall {
            index: startup_index(state, &deployment.model_id, &request.args),
            shared_base,
            executor: state,
            vertex_mint: &self.mint,
            cache: &self.cache,
            headers: OnceCell::new(),
            completion: OnceCell::new(),
            logging,
        };
        self.invoke(&provider, deployment, call_type, request).await
    }

    fn resolve(
        &self,
        request: &mut GenericRequest,
        call_type: AudioCallType,
    ) -> Result<(ChatDeployment, bool), GenericError> {
        let args = &mut request.args;
        let pick = |params: &RequestMap| self.picker.pick(params).map_err(|error| error.class);
        let mut deployment = pick(args)?;
        let shared = text_field(args, "api_base").is_some_and(|base| !base.is_empty())
            && !deployment.api_base.is_empty();
        if call_type == AudioCallType::Speech
            && let Some(Json::Object(fields)) = args.shift_remove(clients::OVERRIDES)
        {
            let switch = text_field(&fields, "custom_llm_provider")
                .filter(|name| !name.is_empty() && *name != Provider::slug(&deployment));
            if !shared && switch.is_some() {
                args.shift_remove("api_key");
                args.shift_remove("extra_headers");
            }
            let native = matches!(
                switch,
                Some("mistral" | "vertex_ai" | "vertex_ai_beta" | "openai")
            );
            args.extend(fields);
            if native {
                args.insert("_betterlite_startup_index".to_owned(), Json::Null);
                deployment = pick(args)?;
            }
        }
        if matches!(Provider::slug(&deployment), "vertex_ai" | "vertex_ai_beta") {
            let mut pins = VertexPins::default();
            pins.deployments.push(PinParams(args.clone()));
            apply_pins(slice::from_mut(&mut deployment), &pins);
        }
        Ok((deployment, shared))
    }

    fn speech_media(&self, args: &mut RequestMap) -> Option<Arc<Media>> {
        let id = text_field(args, MEDIA_KEY)?;
        let media = self.handoff.get(id).filter(|slot| slot.upload.is_none())?;
        if let Some(voice) = &media.voice
            && args.get("voice") == args.get(MEDIA_KEY)
        {
            args.insert("voice".to_owned(), voice.clone());
        }
        Some(media)
    }

    async fn invoke(
        &self,
        provider: &ProviderCall<'_, ServerState>,
        mut deployment: ChatDeployment,
        call_type: AudioCallType,
        request: &mut GenericRequest,
    ) -> Result<Answer, GenericError> {
        let openai = text_field(&request.args, "custom_llm_provider")
            .is_none_or(|name| matches!(name, "" | "openai"));
        let source = openai.then_some(&deployment.provider);
        let failed = |error| failure(error, provider.headers.get(), source);
        match call_type {
            AudioCallType::Speech => {
                let media = self.speech_media(&mut request.args);
                let mut input = speech_input(&request.args).map_err(failed)?;
                input.api_key = input.api_key.or_else(|| media.as_ref()?.api_key.clone());
                if input.api_key.is_some() {
                    deployment.api_key.clone_from(&input.api_key);
                }
                let speech = provider.speech(&deployment, input);
                let served = Box::pin(speech).await.map_err(failed)?;
                let headers = provider.headers.get().cloned();
                let chat = provider.completion.get().cloned();
                Ok(Answer::Speech(Box::new(served), headers, media, chat))
            }
            AudioCallType::Transcription => {
                let missing = || plain_error("the transcription upload is missing");
                let id = text_field(&request.args, "file").ok_or_else(missing)?;
                let slot = self.handoff.get(id).ok_or_else(missing)?;
                let upload = slot.upload.as_ref().ok_or_else(missing)?;
                let data = slot.transcription_args(&request.args);
                let call = TranscriptionCallInput {
                    model: &deployment.litellm_model,
                    data: &data,
                    upload,
                };
                let transcribe = provider.transcription(&deployment, call);
                let served = Box::pin(transcribe).await.map_err(failed)?;
                Ok(Answer::Transcript(Box::new(served), slot))
            }
        }
    }
}

fn startup_index(state: &ServerState, id: &str, args: &RequestMap) -> Option<usize> {
    let rows = &state.executor.deployments;
    let Some(marker) = args.get("_betterlite_startup_index") else {
        return rows.iter().position(|row| row.model_id == id);
    };
    let Json::Number(slot) = marker else {
        return None;
    };
    let index = usize::try_from(slot.as_u64()?).ok()?;
    (rows.get(index)?.model_id == id).then_some(index)
}
