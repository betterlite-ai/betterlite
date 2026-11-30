use std::mem;

use axum::Json;
use axum::body::Body;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::{
    MANAGED_FILE_ID_PREFIX, validate_managed_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;

use self::failure::{Failure, refused_pre_call};
use super::body::{self, RequestJson};
use super::ports::{CancelError, CancelJob, CancelState, cancel_call, caught};
use super::reply;
use crate::api::proxy_endpoint_support::handle_exception_on_proxy;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallInput;

mod failure;
mod providers;

const JOB_ID: &str = "fine_tuning_job_id";
const CALL_ID: &str = "litellm_call_id";
const SELECTOR: &str = "custom_llm_provider";
const HIDDEN_UNIFIED: &str = "unified_finetuning_job_id";
const ROUTER_MISSING: &str = "LLM Router not initialized. Ensure models added to proxy.";
const INVALID_REQUEST: &str =
    "Invalid request, No litellm managed file id or custom_llm_provider provided.";
const NONE_HIDDEN: &str = "'NoneType' object has no attribute '_hidden_params'";
const ATTRIBUTE_ERROR: &str = "AttributeError";

pub(super) struct Caller<'call> {
    pub(super) principal: &'call Principal,
    pub(super) auth: &'call UserAPIKeyAuth,
}

// what the route knows about the request before the flow runs
pub(super) struct Start<'flow, K: PreCallKey> {
    pub(super) state: &'flow CancelState<K>,
    pub(super) caller: &'flow Caller<'flow>,
    pub(super) key: &'flow K,
    pub(super) parts: &'flow Parts,
    pub(super) body: Body,
    pub(super) job_id: &'flow str,
}

struct Flow<'flow, K: PreCallKey> {
    state: &'flow CancelState<K>,
    principal: &'flow Principal,
    auth: &'flow UserAPIKeyAuth,
    key: &'flow K,
    parts: &'flow Parts,
    body: Body,
    job_id: &'flow str,
    data: JsonMap,
}

pub(super) async fn run<K>(start: Start<'_, K>) -> Response
where
    K: PreCallKey,
{
    Flow {
        state: start.state,
        principal: start.caller.principal,
        auth: start.caller.auth,
        key: start.key,
        parts: start.parts,
        body: start.body,
        job_id: start.job_id,
        data: initial_data(start.job_id),
    }
    .answer()
    .await
}

impl<K: PreCallKey> Flow<'_, K> {
    async fn answer(mut self) -> Response {
        match self.attempt().await {
            Ok(response) => response,
            Err(failure) => self.refuse(failure).await,
        }
    }

    async fn attempt(&mut self) -> Result<Response, Failure> {
        let request = self.prepare().await?;
        let job = self.execute(&request).await?;
        self.finish(job).await
    }

    async fn refuse(&self, failure: Failure) -> Response {
        match failure {
            Failure::Response(response) => response,
            Failure::Refused(error) => self.fail(error).await,
        }
    }

    async fn prepare(&mut self) -> Result<RequestJson, Failure> {
        self.check_managed().await?;
        self.pre_call().await?;
        let bytes = self.body_bytes().await?;
        body::request_json(
            self.parts,
            &bytes,
            &self.state.request_body,
            &self.state.limits,
        )
        .map_err(Failure::Response)
    }

    async fn check_managed(&self) -> Result<(), Failure> {
        validate_managed_id(
            self.state.require_managed_files,
            Some(self.job_id),
            ResourceKind::FineTuningJob,
            self.state.managed_files.as_deref(),
            self.principal,
        )
        .await
        .map_err(|error| {
            Failure::Refused(CancelError::Http {
                status: error.status(),
                detail: error.to_string(),
            })
        })
    }

    async fn pre_call(&mut self) -> Result<(), Failure> {
        let input = PreCallInput {
            data: mem::take(&mut self.data),
            request: self.parts,
            key: self.key,
            route_type: RouteType::CancelFineTuningJob,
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

    async fn body_bytes(&mut self) -> Result<Vec<u8>, Failure> {
        let body = mem::replace(&mut self.body, Body::empty());
        match read_body(body, self.state.limits.max_json_bytes).await {
            Ok(bytes) => Ok(bytes),
            Err(BufferError::TooLarge { observed }) => {
                let limit = self.state.limits.max_json_bytes;
                Err(Failure::Response(body_too_large_response(observed, limit)))
            }
            Err(BufferError::Unreadable(_reason)) => {
                Err(Failure::Response(unreadable_body_response()))
            }
        }
    }

    async fn execute(&mut self, request: &RequestJson) -> Result<CancelJob, Failure> {
        let selector = match request {
            RequestJson::Object(object) => object
                .get(SELECTOR)
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
            RequestJson::NonObject(kind) => {
                return Err(Failure::Refused(CancelError::Raised {
                    class: ATTRIBUTE_ERROR,
                    message: format!("'{kind}' object has no attribute 'get'"),
                    status: None,
                }));
            }
        };
        let unified = is_base64_encoded_unified_id(self.job_id, MANAGED_FILE_ID_PREFIX);
        self.cancel_job(selector.as_deref(), unified.as_deref())
            .await
    }

    async fn cancel_job(
        &mut self,
        selector: Option<&str>,
        unified: Option<&str>,
    ) -> Result<CancelJob, Failure> {
        let Some(unified_id) = unified else {
            return self.sdk_cancel(selector).await;
        };
        self.resolved_cancel(unified_id).await
    }

    async fn sdk_cancel(&mut self, selector: Option<&str>) -> Result<CancelJob, Failure> {
        providers::overlay(self.state.providers.as_ref(), selector, &mut self.data)
            .map_err(Failure::Refused)?;
        let call = cancel_call(&self.data).map_err(Failure::Refused)?;
        let Some(called) = self
            .state
            .sdk
            .cancel(&call)
            .await
            .map_err(Failure::Refused)?
        else {
            return Err(Failure::Refused(CancelError::Http {
                status: 400_u16,
                detail: String::from(INVALID_REQUEST),
            }));
        };
        Ok(called)
    }

    async fn resolved_cancel(&self, unified_id: &str) -> Result<CancelJob, Failure> {
        let Some(executor) = self.state.resolved.as_deref() else {
            return Err(Failure::Refused(CancelError::Http {
                status: 500_u16,
                detail: format!("{{'error': '{ROUTER_MISSING}'}}"),
            }));
        };
        let Some(mut called) = executor
            .cancel(&self.data, unified_id)
            .await
            .map_err(Failure::Refused)?
        else {
            return Err(Failure::Refused(CancelError::Raised {
                class: ATTRIBUTE_ERROR,
                message: String::from(NONE_HIDDEN),
                status: None,
            }));
        };
        called.hidden.insert(
            String::from(HIDDEN_UNIFIED),
            JsonValue::String(unified_id.to_owned()),
        );
        Ok(called)
    }

    async fn finish(&mut self, mut job: CancelJob) -> Result<Response, Failure> {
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
        let headers =
            reply::success_headers(self.state, self.auth, &job.hidden).map_err(Failure::Refused)?;
        Ok((headers, Json(job.job)).into_response())
    }

    async fn fail(&self, error: CancelError) -> Response {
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
        reply::exception_response(&exception)
    }
}

fn initial_data(job_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    data.insert(JOB_ID.to_owned(), JsonValue::String(job_id.to_owned()));
    data
}
