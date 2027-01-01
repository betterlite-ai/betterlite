use std::time::Instant;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::{
    InferenceModelKind, resolve_inference_model,
};
use betterlite_core::operation::moderation::{ModerationFailure, route_error};
use betterlite_openai::moderation_execution::ModerationError;
use betterlite_openai::moderation_request::{ModerationInput, ModerationRequest};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use serde::Deserialize;

use super::ModerationState;
use crate::api::request_intake::IntakeCaller;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::CallFailure;

pub(super) type Failure = CallFailure<ModerationFailure>;

// Each stage replaces the data only on success, so the failure hook sees the last completed stage.
pub(super) struct Call<'request> {
    pub(super) id: &'request str,
    pub(super) key: &'request UserAPIKeyAuth,
    pub(super) started: Instant,
    pub(super) data: JsonMap,
}

// Only these fields can cross the provider boundary after preparation added private proxy data.
#[derive(Deserialize)]
struct Hooked {
    model: Option<String>,
    input: ModerationInput,
}

impl Call<'_> {
    pub(super) async fn prepare(
        &mut self,
        state: &ModerationState,
        caller: &IntakeCaller,
        body: &[u8],
    ) -> Result<ModerationRequest, Failure> {
        let mut request = ModerationRequest::parse(body).map_err(|error| {
            Failure::Call(route_error(
                &ModerationError::Request(error),
                &state.server.redactor,
            ))
        })?;
        self.attach(state, caller, &request)?;
        let model = resolve_inference_model(
            self.data.get("model").and_then(JsonValue::as_str),
            &state.defaults,
            None,
            None,
            InferenceModelKind::Moderation,
        )
        .ok_or_else(|| {
            Failure::Call(ModerationFailure {
                status: 400,
                error_type: Some(String::from("invalid_request_error")),
                param: Some(String::from("model")),
                code: Some(String::from("moderation_model_required")),
                message: String::from(
                    "the request names no moderation model and general_settings.moderation_model is not set",
                ),
            })
        })?;
        self.data
            .insert(String::from("model"), JsonValue::String(model));
        state
            .hooks
            .before_dispatch(self.key, &mut self.data)
            .await
            .map_err(Failure::Hook)?;
        let hooked: Hooked = convert(&self.data).map_err(Failure::Hook)?;
        request.input = hooked.input;
        request.model = hooked.model;
        Ok(request)
    }

    fn attach(
        &mut self,
        state: &ModerationState,
        caller: &IntakeCaller,
        request: &ModerationRequest,
    ) -> Result<(), Failure> {
        let mut attached: JsonMap = convert(request).map_err(Failure::Hook)?;
        attached.append(&mut self.data);
        self.data = attached;
        let encoded = serde_json::to_vec(&self.data)
            .map_err(|error| Failure::Hook(ProxyHookError::Other(error.to_string())))?;
        let prepared = state
            .preparation
            .prepare(caller, &encoded)
            .map_err(|error| {
                Failure::Call(ModerationFailure {
                    status: error.status.as_u16(),
                    error_type: Some(error.error_type.to_owned()),
                    param: error.param,
                    code: None,
                    message: error.message,
                })
            })?;
        self.data = convert(&prepared).map_err(Failure::Hook)?;
        Ok(())
    }
}
