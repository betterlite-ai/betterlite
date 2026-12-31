pub(super) mod clients;
pub(crate) mod handoff;
mod reply;

use std::slice;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
use betterlite_core::api::speech_chat_bridge::response::completion_cost;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::provider::Provider;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::generic_attempts::ExecutorCallbacks;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater as _};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use betterlite_vertex::token_cache::CredentialCache;
use rust_decimal::Decimal;
use uuid::Uuid;

use self::handoff::UploadHandoff;
use self::reply::{Answer, failure};
use super::error::RouterCallsError;
use super::{CallExecutors, RouterSeam};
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
}

pub(super) fn audio_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    picker: Arc<ChatTarget>,
) -> Result<(Arc<AudioExecutor>, CallExecutors), RouterCallsError> {
    let runtime = seam.runtime.ok_or(RouterPortError::MissingTokenLimits)?;
    let clock: Arc<dyn WrapperClock> = Arc::new(Runtime {
        start: Instant::now(),
    });
    let audio = Arc::new(AudioExecutor {
        state: Arc::downgrade(state),
        picker,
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
            index: startup_index(&state, &deployment.model_id, &request.args),
            shared_base,
            executor: state.as_ref(),
            vertex_mint: &self.mint,
            cache: &self.cache,
            headers: OnceLock::new(),
            completion: OnceLock::new(),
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
        let mut deployment = pick(args)?;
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

    async fn invoke(
        &self,
        provider: &ProviderCall<'_, ServerState>,
        mut deployment: ChatDeployment,
        request: &mut GenericRequest,
    ) -> Result<Answer, GenericError> {
        let lookup =
            |field: &str| text_field(&request.args, field).and_then(|id| self.handoff.get(id));
        let openai = text_field(&request.args, "custom_llm_provider")
            .is_none_or(|name| matches!(name, "" | "openai"));
        let source = openai.then_some(&deployment.provider);
        let failed = |error| failure(error, provider.headers.get(), source);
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
                let speech = provider.speech(&deployment, input);
                let mut served = Box::pin(speech).await.map_err(failed)?;
                served.response_cost = self
                    .completion_cost(provider, request)
                    .await
                    .or(served.response_cost);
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
                let transcribe = provider.transcription(&deployment, call);
                let served = Box::pin(transcribe).await.map_err(failed)?;
                Ok(Answer::Transcript(Box::new(served), slot))
            }
            other => Err(GenericError::UnknownCallType(other.to_owned())),
        }
    }
}

impl AudioExecutor {
    // LiteLLM bills a Gemini speech call as the chat completion the bridge ran
    async fn completion_cost(
        &self,
        provider: &ProviderCall<'_, ServerState>,
        request: &GenericRequest,
    ) -> Option<Decimal> {
        let chat = provider.completion.get()?;
        let now = self.clock.now();
        let update = MetadataUpdate {
            logging: None,
            call_type: "acompletion",
            model: text_field(&request.args, "model"),
            request: &request.args,
            times: CallTimes {
                start: now,
                end: now,
            },
            answer: Some(chat),
        };
        let mut hidden = JsonObject::new();
        self.metadata.update(Some(&mut hidden), update).await;
        completion_cost(&hidden)
    }
}

// ChatTarget honors the router's startup slot even when several rows share a model id.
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
