use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::file_size::UploadErrorFacts;
use betterlite_models::model_registration::JsonObject;

use super::AudioState;
use super::calls::{AudioCallType, AudioFailure, generic_failure};
use super::headers::{fill_user, request_call_id};
use super::render;
use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::management_effects::wrapper::default_management_auth;

// one speech or transcription request as the handler's proxy steps read it
pub(super) struct AudioCall<'call> {
    pub(super) state: &'call AudioState,
    pub(super) caller: &'call IntakeCaller,
    pub(super) key: UserAPIKeyAuth,
    pub(super) call_id: String,
    pub(super) call_type: AudioCallType,
    pub(super) include_call_id: bool,
}

// what ended a call inside LiteLLM's try block: the exception post_call_failure_hook gets, and the route's answer
pub(super) struct Failed {
    pub(super) failure: AudioFailure,
    pub(super) response: Response,
}

impl<'call> AudioCall<'call> {
    // user_api_key_auth hands the handler a key; without an auth stage LiteLLM's is an empty UserAPIKeyAuth
    pub(super) fn start(
        state: &'call AudioState,
        caller: &'call IntakeCaller,
        call_type: AudioCallType,
    ) -> Result<Self, Box<Response>> {
        let call_id = request_call_id(&caller.headers);
        let sections = &state.config.sections;
        let include_call_id = sections.error_body_call_id.include_call_id_in_error_body;
        let source = caller
            .auth
            .as_ref()
            .and_then(|auth| auth.principal.source_key.0.as_ref());
        match default_management_auth(source) {
            Ok(key) => Ok(Self {
                state,
                caller,
                key,
                call_id,
                call_type,
                include_call_id,
            }),
            Err(error) => {
                let failure = generic_failure(error.to_string(), None, None, None, None);
                let answer = AudioFailure::Other(failure);
                let response = render::failure(call_type, answer, &call_id, include_call_id);
                Err(Box::new(response))
            }
        }
    }

    // the failure as the route renders it
    pub(super) fn fail(&self, failure: AudioFailure) -> Box<Failed> {
        let rendered = failure.clone();
        let response = render::failure(
            self.call_type,
            rendered,
            &self.call_id,
            self.include_call_id,
        );
        Box::new(Failed { failure, response })
    }

    // a size refusal render::refused answers, which the failure hook sees as the same facts
    pub(super) fn refuse(&self, facts: UploadErrorFacts, message: String) -> Box<Failed> {
        let failure = AudioFailure::Proxy(generic_failure(
            message.clone(),
            Some(facts.error_type.to_owned()),
            Some(facts.param.to_owned()),
            Some(facts.status),
            Some(facts.code.to_owned()),
        ));
        let response = render::refused(facts, message, &self.call_id, self.include_call_id);
        Box::new(Failed { failure, response })
    }

    // the except block: post_call_failure_hook over the data held so far, its answer dropped, then the route's own error
    pub(super) async fn answer_failure(&self, data: &JsonObject, failed: Failed) -> Response {
        self.state
            .hooks
            .post_call_failure_hook(&self.key, data, &failed.failure)
            .await;
        failed.response
    }

    // add_litellm_data_to_request over the data held so far, then the key's user_id when the body names no user
    pub(super) fn prepare(&self, data: &mut JsonObject) -> Result<(), Box<Failed>> {
        let encoded = serde_json::to_vec(&*data).map_err(|error| {
            self.fail(AudioFailure::Other(generic_failure(
                error.to_string(),
                None,
                None,
                None,
                None,
            )))
        })?;
        let prepared = self
            .state
            .preparation
            .prepare(self.caller, &encoded)
            .map_err(|failure| self.fail(intake_failure(failure)))?;
        *data = prepared;
        fill_user(data, self.caller.auth.as_ref());
        Ok(())
    }

    // pre_call_hook with the route's call type; a refusal keeps the data the failure hook then sees
    pub(super) async fn pre_call(&self, data: &mut JsonObject) -> Result<(), Box<Failed>> {
        self.state
            .hooks
            .pre_call_hook(self.call_type, &self.key, data)
            .await
            .map_err(|failure| self.fail(failure))
    }

    // the served call: the spawned success status, then the headers hook's headers laid over the route's own
    pub(super) async fn served(
        &self,
        data: &JsonObject,
        response: &JsonValue,
        headers: &mut HeaderMap,
    ) {
        let hooks = &self.state.hooks;
        hooks.request_succeeded(&self.call_id);
        let request_headers = &self.caller.headers;
        let added = hooks
            .response_headers_hook(&self.key, data, response, request_headers)
            .await;
        headers.extend(added);
    }
}

// add_litellm_data_to_request raises a ProxyException with its type and param
fn intake_failure(failure: IntakeFailure) -> AudioFailure {
    AudioFailure::Proxy(generic_failure(
        failure.message,
        Some(failure.error_type.to_owned()),
        failure.param,
        Some(failure.status.as_u16()),
        None,
    ))
}
