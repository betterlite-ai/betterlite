use std::collections::BTreeMap;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_core::api::realtime_contracts::config::{BaseRealtimeConfig, Environment};
use betterlite_core::api::realtime_contracts::error::HeaderMap;
use betterlite_core::api::realtime_contracts::events::{
    AudioTranscriptionUsage, RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_core::api::realtime_contracts::transport::RealtimeMessage;
use betterlite_models::decisions::Json as ContractJson;
// ast-grep-ignore: no-long-names
use betterlite_vertex::gemini_live_client::decode::decode_gemini_live_client_event as decode_client_event;
use betterlite_vertex::gemini_live_frames::decode::decode_gemini_live_frame;
use betterlite_vertex::gemini_live_setup::endpoint::connect_url;
use betterlite_vertex::gemini_live_setup::error::LiveSetupError;
use betterlite_vertex::gemini_live_setup::settings::LiveSetupSettings;
use betterlite_vertex::vertex_live::session::VertexLiveInput;
use secrecy::{ExposeSecret as _, SecretString};

use super::chirp::ChirpSession;
use super::error::GeminiLiveError;
use super::gemini::{GeminiLive, LiveSession};
use super::json::{caller_state, response_typed_dict};

#[async_trait]
impl BaseRealtimeConfig for GeminiLive {
    type Error = GeminiLiveError;
    type Backend = ChirpSession;

    fn validate_environment(
        &self,
        environment: &Environment<'_>,
    ) -> Result<HeaderMap, GeminiLiveError> {
        let session = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*session {
            // LiteLLM raises a missing key from get_complete_url; the frozen contract cannot, so it is refused here before the dial
            LiveSession::Studio {
                environment_key, ..
            } => {
                if environment.api_key.is_none() && environment_key.is_none() {
                    return Err(GeminiLiveError::Setup(LiveSetupError::MissingApiKey));
                }
                Ok(environment.headers.clone())
            }
            // VertexAIRealtimeConfig.validate_environment adds its bearer token and project to the caller's headers
            LiveSession::Vertex { policy, .. } => {
                let mut headers = environment.headers.clone();
                for (name, value) in policy.environment(&BTreeMap::new()) {
                    let _replaced = headers.insert(name, ContractJson::Text(value));
                }
                Ok(headers)
            }
        }
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        api_key: Option<&str>,
    ) -> String {
        let session = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*session {
            LiveSession::Studio {
                environment_key, ..
            } => {
                let explicit_key = api_key.map(|key| SecretString::from(key.to_owned()));
                match connect_url(api_base, explicit_key.as_ref(), environment_key.as_ref()) {
                    Ok(url) => url.expose_secret().to_owned(),
                    // the URL carries the key in its query, so only the failure is ever logged
                    Err(error) => {
                        tracing::debug!(
                            %error,
                            "Gemini Realtime: the backend URL could not be built"
                        );
                        String::new()
                    }
                }
            }
            LiveSession::Vertex { policy, .. } => policy.complete_url(api_base),
        }
    }

    fn transform_realtime_request(
        &self,
        message: &str,
        model: &str,
        session_configuration_request: Option<&str>,
    ) -> Result<Vec<RealtimeMessage>, GeminiLiveError> {
        let mut session = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let limit = self.limits.max_event_bytes;
        let settings = LiveSetupSettings {
            catalog: self.catalog.as_ref(),
            schema: &self.schema,
            defer_setup: self.defer_setup,
        };
        let frames = match &mut *session {
            LiveSession::Studio { client, .. } => {
                let event = decode_client_event(message.as_bytes(), limit)?;
                client.transform_realtime_request(
                    &event,
                    model,
                    session_configuration_request,
                    &settings,
                )?
            }
            LiveSession::Vertex { policy, client, .. } => {
                let input = VertexLiveInput {
                    policy,
                    catalog: self.catalog.as_ref(),
                    schema: &self.schema,
                    model,
                    session_configuration_request,
                };
                client.transform_realtime_request(message.as_bytes(), limit, &input)?
            }
        };
        Ok(frames.into_iter().map(RealtimeMessage::Text).collect())
    }

    fn is_setup_message(&self, message: &ContractJson) -> bool {
        match message {
            ContractJson::Object(fields) => fields.contains_key("setup"),
            ContractJson::Null
            | ContractJson::Bool(_)
            | ContractJson::Number(_)
            | ContractJson::Text(_)
            | ContractJson::List(_) => false,
        }
    }

    fn is_content_message(&self, message: &ContractJson) -> bool {
        match message {
            ContractJson::Object(fields) => ["realtimeInput", "clientContent", "toolResponse"]
                .iter()
                .any(|key| fields.contains_key(*key)),
            ContractJson::Null
            | ContractJson::Bool(_)
            | ContractJson::Number(_)
            | ContractJson::Text(_)
            | ContractJson::List(_) => false,
        }
    }

    fn requires_session_configuration(&self) -> bool {
        // LiteLLM's requires_session_configuration is not litellm.gemini_live_defer_setup
        !self.defer_setup
    }

    fn session_configuration_request(&self, model: &str) -> Option<String> {
        self.configuration(model)
    }

    fn session_created_event(
        &self,
        model: &str,
        logging_session_id: &str,
        session_configuration_request: Option<&str>,
    ) -> Option<ContractJson> {
        self.created(model, logging_session_id, session_configuration_request)
    }

    fn session_close_usage(&self, model: &str) -> Option<AudioTranscriptionUsage> {
        self.usage(model)
    }

    fn transform_realtime_response(
        &self,
        message: &RealtimeMessage,
        model: &str,
        input: &RealtimeResponseTransformInput,
    ) -> Result<RealtimeResponseTypedDict, GeminiLiveError> {
        let mut frame = decode_gemini_live_frame(message, self.limits.max_event_bytes)?;
        let caller = caller_state(input);
        let answer = {
            let mut session = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            self.respond(&mut frame, &caller, model, &mut session)?
        };
        Ok(response_typed_dict(answer))
    }
}
