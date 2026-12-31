use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::allowed_response_headers;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_call_contract::{GenericCallExecutor as _, GenericRequest};
use http::HeaderMap;
use uuid::Uuid;

use super::calls::{
    AudioCallType, AudioFailure, HttpFailure, ServedSpeech, ServedTranscription, generic_failure,
};
use super::render::detail_response;
use super::steps::{AudioCall, Failed};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::audio_executors::{
    AudioExecutor, MEDIA_KEY, SPEECH, TRANSCRIPTION,
};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::app::inference::router_routing::failure::{audio_failure, class_failure};
use crate::app::inference::router_routing::{audio_routing, routed};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::state::ServerState;

struct Direct {
    audio: Arc<AudioExecutor>,
    caller: Option<Arc<UserAPIKeyAuth>>,
    route: &'static str,
}

#[async_trait]
impl MessagesDispatch for Direct {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let request = GenericRequest {
            call_type: self.route.to_owned(),
            args: converted(data).map_err(|class| class_failure(&class))?,
            logging: None,
            caller: self.caller.clone(),
        };
        let outcome = self.audio.call(request).await.map_err(audio_failure)?;
        routed(outcome)
    }
}

pub(super) struct Routed {
    pub(super) speech: Option<ServedSpeech>,
    body: JsonMap,
    pub(super) hidden: JsonMap,
}

pub(super) fn internal(message: &str) -> AudioFailure {
    tracing::error!(%message, "audio routing failed");
    AudioFailure::Other(generic_failure(message.to_owned(), None, None, None, None))
}

impl AudioCall<'_> {
    pub(super) async fn route(
        &self,
        server: &Arc<ServerState>,
        request: &JsonObject,
        upload: Option<ProcessedAudioFile>,
    ) -> Result<Routed, Box<Failed>> {
        let calls =
            router_calls(server).map_err(|error| self.fail(internal(&error.to_string())))?;
        let key = Uuid::new_v4().to_string();
        let held = calls
            .audio
            .handoff
            .register(&key, upload, request)
            .map_err(|error| self.fail(internal(&error.to_string())))?;
        let (route, data) = self
            .arguments(request, &key)
            .map_err(|error| self.fail(error))?;
        let answer = self
            .steps(server, &calls, route, &data)
            .call(data, auth_is_proxy_admin(&self.key), None)
            .await
            .map_err(|error| self.route_failure(error))?;
        let MessagesOutcome::Message { body, hidden } = answer else {
            return Err(self.fail(internal("audio returned an unexpected stream")));
        };
        let speech = held
            .media
            .speech
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Ok(Routed {
            speech,
            body,
            hidden,
        })
    }

    fn route_failure(&self, error: MessagesCallError) -> Box<Failed> {
        if self.call_type == AudioCallType::Speech
            && let Some(detail) = error.http_detail()
        {
            let http = Box::new(HttpFailure {
                status: error.status(),
                detail: error.to_string(),
                headers: HeaderMap::new(),
            });
            return Box::new(Failed {
                response: detail_response(&http, &self.call_id, detail),
                failure: AudioFailure::Http(http),
            });
        }
        self.fail(failure(error))
    }

    fn arguments(
        &self,
        request: &JsonObject,
        key: &str,
    ) -> Result<(&'static str, JsonMap), AudioFailure> {
        let mut data: JsonMap =
            converted(request).map_err(|class| failure(class_failure(&class)))?;
        // Deployment identity and outbound URLs belong to the router and server configuration.
        for field in [
            "api_base",
            "base_url",
            "_betterlite_startup_index",
            "model_info",
        ] {
            data.remove(field);
        }
        data.insert(
            "litellm_call_id".to_owned(),
            JsonValue::String(self.call_id.clone()),
        );
        let route = match self.call_type {
            AudioCallType::Speech => {
                data.insert(MEDIA_KEY.to_owned(), JsonValue::String(key.to_owned()));
                SPEECH
            }
            AudioCallType::Transcription => {
                data.insert("file".to_owned(), JsonValue::String(key.to_owned()));
                TRANSCRIPTION
            }
        };
        Ok((route, data))
    }

    fn steps(
        &self,
        server: &ServerState,
        calls: &RouterCalls,
        route: &'static str,
        data: &JsonMap,
    ) -> MessagesCallSteps {
        let caller = self
            .caller
            .auth
            .as_ref()
            .map(|_| Arc::new(self.key.clone()));
        let read_through = server.model_read_through.read_through.clone();
        let handle = &server.shared.router;
        let explicit =
            data.contains_key("api_key") || data.contains_key("router_settings_override");
        let replan = read_through.is_some() && !explicit && self.state.user_model.is_none();
        let routing = audio_routing(route, handle, &calls.single, caller.clone(), replan);
        let parts = MessagesCallParts {
            dispatch: Arc::new(Direct {
                audio: Arc::clone(&calls.audio),
                caller,
                route,
            }),
            routing,
            read_through,
            mock: server.config.sections.mock_testing_params,
            user_model: self.state.user_model.clone(),
        };
        MessagesCallSteps::new(route, parts)
    }
}

impl Routed {
    pub(super) fn transcript(mut self) -> Result<(ServedTranscription, JsonMap), AudioFailure> {
        let additional_headers = self
            .hidden
            .remove("additional_headers")
            .map(converted)
            .transpose()
            .map_err(|class| failure(class_failure(&class)))?
            .unwrap_or_default();
        let text = |name: &str| {
            self.hidden
                .get(name)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        let served = ServedTranscription {
            response: converted(self.body).map_err(|class| failure(class_failure(&class)))?,
            additional_headers,
            model_id: text("model_id").unwrap_or_default(),
            api_base: text("api_base").unwrap_or_default(),
            cache_key: text("cache_key"),
        };
        Ok((served, self.hidden))
    }
}

fn failure(error: MessagesCallError) -> AudioFailure {
    if let MessagesCallError::Call(call) = error {
        let mut exception = generic_failure(
            call.message,
            Some(call.error_type.unwrap_or_default()),
            None,
            call.status,
            None,
        );
        exception.param = call.param;
        if let Some(headers) = call.provider_headers {
            let received = (*headers).into_iter().collect();
            exception.headers = allowed_response_headers(&BTreeMap::new(), &received);
        }
        return AudioFailure::Other(exception);
    }
    if matches!(error, MessagesCallError::Blocked) {
        let mut denied = generic_failure(
            error.to_string(),
            Some(String::new()),
            None,
            Some(error.status()),
            None,
        );
        denied.param = None;
        return AudioFailure::Other(denied);
    }
    AudioFailure::Other(generic_failure(
        error.to_string(),
        None,
        None,
        Some(error.status()),
        None,
    ))
}
