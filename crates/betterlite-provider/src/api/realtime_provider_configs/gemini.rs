use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::events::AudioTranscriptionUsage;
use betterlite_core::api::vertex_realtime_factory::VertexLiveTarget;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json as ContractJson;
use betterlite_vertex::gemini_live_accounting::error::LiveAccountingError;
use betterlite_vertex::gemini_live_accounting::transcription::{
    TranscriptionUsage, consume_transcript_estimate,
};
use betterlite_vertex::gemini_live_client::state::LiveSessionState;
use betterlite_vertex::gemini_live_client::transform::{FunctionResponseId, LiveClient};
use betterlite_vertex::gemini_live_frames::decode::LiveFrame;
use betterlite_vertex::gemini_live_frames::error::LiveFrameError;
use betterlite_vertex::gemini_live_frames::state::{CallerState, FrameResponse};
use betterlite_vertex::gemini_live_frames::transform::{
    ResponseContext, transform_realtime_response,
};
use betterlite_vertex::gemini_live_setup::automatic;
use betterlite_vertex::gemini_live_setup::created::session_created;
use betterlite_vertex::gemini_live_setup::settings::LiveSetupSettings;
use betterlite_vertex::vertex_live::client::VertexLiveClient;
use betterlite_vertex::vertex_live::policy::VertexLivePolicy;
use secrecy::SecretString;
use uuid::Uuid;

use super::json::contract_value;

// LiteLLM's GeminiRealtimeConfig over the B1378 to B1394 parts; VertexAIRealtimeConfig is the same class with a policy, so the arm keeps one session enum
pub struct GeminiLive {
    pub(super) catalog: Arc<ModelCatalog>,
    pub(super) schema: SchemaSettings,
    pub(super) defer_setup: bool,
    pub(super) limits: ApiLimits,
    pub(super) state: Mutex<LiveSession>,
}

// the two ways a live arm starts: Studio with its environment key, or Vertex with the target the request resolved
pub enum LiveSource {
    Studio(Option<SecretString>),
    Vertex(VertexLiveTarget),
}

// the backend the arm talks to, and the per-session state every frame transform reads
pub(super) enum LiveSession {
    Studio {
        environment_key: Option<SecretString>,
        client: LiveClient,
        session_id: String,
    },
    Vertex {
        policy: VertexLivePolicy,
        client: VertexLiveClient,
        session_id: String,
    },
}

impl GeminiLive {
    #[must_use]
    pub fn new(
        catalog: Arc<ModelCatalog>,
        schema: SchemaSettings,
        defer_setup: bool,
        limits: ApiLimits,
        source: LiveSource,
    ) -> Self {
        let state = match source {
            LiveSource::Studio(environment_key) => LiveSession::studio(environment_key),
            LiveSource::Vertex(target) => LiveSession::vertex(target),
        };
        Self {
            catalog,
            schema,
            defer_setup,
            limits,
            state: Mutex::new(state),
        }
    }

    pub(super) fn respond(
        &self,
        frame: &mut LiveFrame,
        caller: &CallerState,
        model: &str,
        session: &mut LiveSession,
    ) -> Result<FrameResponse, LiveFrameError> {
        let mut uuids = Uuid::new_v4;
        match session {
            LiveSession::Studio {
                client, session_id, ..
            } => {
                let context = ResponseContext {
                    model,
                    logging_session_id: session_id.as_str(),
                    catalog: self.catalog.as_ref(),
                };
                transform_realtime_response(frame, caller, &mut client.state, &context, &mut uuids)
            }
            LiveSession::Vertex {
                client, session_id, ..
            } => {
                let context = ResponseContext {
                    model,
                    logging_session_id: session_id.as_str(),
                    catalog: self.catalog.as_ref(),
                };
                transform_realtime_response(
                    frame,
                    caller,
                    &mut client.client.state,
                    &context,
                    &mut uuids,
                )
            }
        }
    }

    // the catalog, schema and defer switch every setup path reads as one value
    pub(super) fn setup_settings(&self) -> LiveSetupSettings<'_> {
        LiveSetupSettings {
            catalog: self.catalog.as_ref(),
            schema: &self.schema,
            defer_setup: self.defer_setup,
        }
    }

    pub(super) fn configuration(&self, model: &str) -> Option<String> {
        let settings = self.setup_settings();
        let session = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        session.configuration_request(&settings, model)
    }

    pub(super) fn created(
        &self,
        model: &str,
        logging_session_id: &str,
        session_configuration_request: Option<&str>,
    ) -> Option<ContractJson> {
        let event_id = Uuid::new_v4().to_string();
        let event = match session_created(
            model,
            logging_session_id,
            session_configuration_request,
            &event_id,
        ) {
            Ok(event) => event,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "Gemini Realtime: the session.created event could not be built"
                );
                return None;
            }
        };
        let json = match contract_value(&event) {
            Ok(json) => json,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "Gemini Realtime: the session.created event could not be encoded"
                );
                return None;
            }
        };
        // the relay hands the trace id only here, so a deferred session's frames report the real id from now on
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .store_session_id(logging_session_id);
        Some(json)
    }

    pub(super) fn usage(&self, model: &str) -> Option<AudioTranscriptionUsage> {
        let estimate = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .consume_transcript(self.catalog.as_ref(), model);
        let usage = match estimate {
            Ok(usage) => usage,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "Gemini Realtime: the input transcription usage could not be estimated"
                );
                return None;
            }
        };
        let reported = usage?;
        match contract_value(&reported) {
            Ok(encoded) => Some(encoded),
            Err(error) => {
                tracing::debug!(%error, "Gemini Realtime: the usage could not be encoded");
                None
            }
        }
    }
}

impl LiveSession {
    fn studio(environment_key: Option<SecretString>) -> Self {
        let client = LiveClient {
            state: LiveSessionState::default(),
            // Google AI Studio accepts the id on functionResponses
            function_response_id: FunctionResponseId::Include,
        };
        Self::Studio {
            environment_key,
            client,
            session_id: Uuid::new_v4().to_string(),
        }
    }

    fn vertex(target: VertexLiveTarget) -> Self {
        let VertexLiveTarget {
            project,
            region,
            access_token,
            ..
        } = target;
        Self::Vertex {
            policy: VertexLivePolicy {
                project,
                region,
                access_token,
            },
            client: VertexLiveClient::default(),
            session_id: Uuid::new_v4().to_string(),
        }
    }

    fn consume_transcript(
        &mut self,
        catalog: &ModelCatalog,
        model: &str,
    ) -> Result<Option<TranscriptionUsage>, LiveAccountingError> {
        match self {
            Self::Studio { client, .. } => {
                consume_transcript_estimate(&mut client.state, catalog, model)
            }
            Self::Vertex { client, .. } => {
                consume_transcript_estimate(&mut client.client.state, catalog, model)
            }
        }
    }

    fn configuration_request(
        &self,
        settings: &LiveSetupSettings<'_>,
        model: &str,
    ) -> Option<String> {
        match self {
            Self::Studio { .. } => automatic::session_configuration_request(model, settings)
                .inspect_err(|error| {
                    tracing::debug!(
                        %error,
                        "Gemini Realtime: the automatic setup could not be built"
                    );
                })
                .ok()
                .flatten(),
            Self::Vertex { policy, .. } => policy
                .session_configuration_request(model)
                .inspect_err(|error| {
                    tracing::debug!(%error, "Vertex AI Realtime: the setup could not be built");
                })
                .ok(),
        }
    }

    // the frames transform needs a session id and the trait only ever hands one to session_created_event, so a fresh per-session uuid stands in until then
    fn store_session_id(&mut self, logging_session_id: &str) {
        match self {
            Self::Studio { session_id, .. } | Self::Vertex { session_id, .. } => {
                logging_session_id.clone_into(session_id);
            }
        }
    }
}
