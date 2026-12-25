use std::mem;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;

use self::failure::{Failure, raised, refused_pre_call};
use super::ports::{TuningError, TuningJob, TuningState, caught};
use crate::api::fine_tuning_reply;
use crate::api::proxy_endpoint_support::handle_exception_on_proxy;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;

pub(super) mod create;
mod failure;
pub(super) mod list;
mod providers;
pub(super) mod retrieve;

const CALL_ID: &str = "litellm_call_id";
pub(super) const ROUTER_MISSING: &str = "LLM Router not initialized. Ensure models added to proxy.";
pub(super) const INVALID_REQUEST: &str =
    "Invalid request, No litellm managed file id or custom_llm_provider provided.";
pub(super) const TARGET_NAMES: &str = "target_model_names on list fine-tuning jobs must be a list of one model name. Example: ['gpt-4o']";
pub(super) const ATTRIBUTE_ERROR: &str = "AttributeError";
pub(super) const VALUE_ERROR: &str = "ValueError";
pub(super) const HIDDEN_UNIFIED_FILE: &str = "unified_file_id";
pub(super) const HIDDEN_UNIFIED_JOB: &str = "unified_finetuning_job_id";
pub(super) const NONE_TRAINING_FILE: &str =
    "'NoneType' object has no attribute 'training_file' and no __dict__ for setting new attributes";
pub(super) const NONE_HIDDEN: &str = "'NoneType' object has no attribute '_hidden_params'";

pub(super) struct Caller<'call> {
    pub(super) principal: &'call Principal,
    pub(super) auth: &'call UserAPIKeyAuth,
}

// what the route knows about the request before the flow runs
pub(super) struct Start<'flow, K: PreCallKey> {
    pub(super) state: &'flow TuningState<K>,
    pub(super) caller: &'flow Caller<'flow>,
    pub(super) key: &'flow K,
    pub(super) parts: &'flow Parts,
    pub(super) body: Body,
}

struct Flow<'flow, K: PreCallKey> {
    state: &'flow TuningState<K>,
    principal: &'flow Principal,
    auth: &'flow UserAPIKeyAuth,
    key: &'flow K,
    parts: &'flow Parts,
    data: JsonMap,
}

impl<K: PreCallKey> Flow<'_, K> {
    async fn pre_call(&mut self, route_type: RouteType) -> Result<(), Failure> {
        let input = PreCallInput {
            data: mem::take(&mut self.data),
            request: self.parts,
            key: self.key,
            route_type,
            version: Some(self.state.version.as_str()),
            model: None,
            skip_guardrails: false,
        };
        match self.state.pre_call.pre_call(input).await {
            Ok(output) => {
                self.data = output.data;
                Ok(())
            }
            Err(error) => {
                self.data = error.data;
                Err(Failure::Refused(refused_pre_call(error.failure)))
            }
        }
    }

    async fn job_response(&mut self, mut job: TuningJob) -> Result<Response, Failure> {
        match self
            .state
            .hooks
            .success(&mut self.data, self.auth, &job)
            .await
        {
            Ok(Some(replacement)) => job = replacement,
            Ok(None) => {}
            Err(error) => return Err(Failure::Refused(error)),
        }
        let call_id = self
            .data
            .get(CALL_ID)
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        self.state.hooks.success_status(call_id);
        let headers = fine_tuning_reply::success_headers(
            self.state.version.as_str(),
            self.state.detailed_timing,
            self.auth,
            &job.hidden,
            None,
        )
        .map_err(|error| Failure::Refused(raised("TypeError", error.to_string())))?;
        Ok((headers, Json(job.job)).into_response())
    }

    async fn fail(&self, error: TuningError) -> Response {
        self.state
            .hooks
            .failure(&self.data, self.auth, &error)
            .await;
        let exception = handle_exception_on_proxy(
            caught(&error),
            None,
            &*self.state.proxy_diagnostics.notices,
            None,
        );
        fine_tuning_reply::exception_response(&exception)
    }

    async fn refuse(&self, failure: Failure) -> Response {
        match failure {
            Failure::Response(response) => *response,
            Failure::Refused(error) => self.fail(error).await,
        }
    }
}

async fn validate_managed<K>(
    state: &TuningState<K>,
    principal: &Principal,
    resource_id: Option<&str>,
    kind: ResourceKind,
) -> Result<(), Failure>
where
    K: PreCallKey,
{
    let checked = validate_managed_id(
        state.require_managed_files,
        resource_id,
        kind,
        state.managed_files.as_deref(),
        principal,
    )
    .await;
    checked.map_err(|error| {
        Failure::Refused(TuningError::Http {
            status: error.status(),
            detail: error.to_string(),
        })
    })
}

async fn incoming_body(limit: usize, incoming: Body) -> Result<Bytes, Box<Response>> {
    match read_body(incoming, limit).await {
        Ok(bytes) => Ok(bytes),
        Err(BufferError::TooLarge { observed }) => {
            Err(Box::new(body_too_large_response(observed, limit)))
        }
        Err(BufferError::Unreadable(_reason)) => Err(Box::new(unreadable_body_response())),
    }
}

fn router_missing() -> Failure {
    Failure::Refused(TuningError::Http {
        status: 500_u16,
        detail: format!("{{'error': '{ROUTER_MISSING}'}}"),
    })
}

pub(super) fn invalid_request() -> TuningError {
    TuningError::Http {
        status: 400_u16,
        detail: String::from(INVALID_REQUEST),
    }
}
