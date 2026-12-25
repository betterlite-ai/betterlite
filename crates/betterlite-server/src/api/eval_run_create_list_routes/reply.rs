use std::collections::BTreeMap;
use std::time::TryFromFloatSecsError;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_http::error::EvalHttpError;
use betterlite_core::api::eval_run_create_list::error::{EvalRunCallError, EvalRunFailure};
use betterlite_error::envelope::{allowed_response_headers, is_unsafe_header_name};
use betterlite_error::error::class_message;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::evals::error::EvalsError;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use thiserror::Error;

use super::sdk::Answer;
use super::{Call, VERSION};
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::eval_call_route::EvalRouteError;
use crate::api::response_tail::{header_cost, header_input, logging_view};
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::vector_store_routes::projection::wire_text;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::step_port::PreCallOutput;
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::proxy_logging::state::FailureCall;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
// ast-grep-ignore: no-long-names - ProxyLogging's shared hook retains the Python name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as response_headers;
use crate::sse_error_frames::exception_detail_parts;

#[derive(Debug, Error)]
pub(super) enum Failure {
    #[error(transparent)]
    Admission(#[from] PreCallFailure),
    #[error(transparent)]
    Replacement(HttpException),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Routing(#[from] EvalRouteError),
    #[error(transparent)]
    Argument(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("data_source is required")]
    MissingSource,
    #[error("timeout must be a nonnegative duration in seconds")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Sdk(#[from] EvalRunFailure),
}

impl Failure {
    fn exception(self, redactor: &Redactor) -> ProxyException {
        let invalid = |field: String| {
            let message = format!("invalid or missing {field}");
            (400, JsonValue::String(message), Some(field))
        };
        let (status, detail, param) = match self {
            Self::Admission(PreCallFailure::Proxy(exception)) => return *exception,
            Self::Admission(PreCallFailure::Http { status, detail }) => (status, detail, None),
            Self::Admission(PreCallFailure::RateLimited(error)) => {
                return rate_limited_exception(&error);
            }
            Self::Replacement(error) => (error.status, JsonValue::String(error.detail), None),
            Self::Redaction(_) => (500, JsonValue::from("redaction is unavailable"), None),
            Self::Routing(error) => {
                let detail = error
                    .http_detail()
                    .unwrap_or_else(|| JsonValue::from(error.to_string()));
                (error.status(), detail, None)
            }
            Self::Argument(error) => invalid(error.path().to_string()),
            Self::MissingSource => invalid("data_source".to_owned()),
            Self::Timeout(_) => invalid("timeout".to_owned()),
            Self::Sdk(failure) => return provider_exception(&failure, redactor),
        };
        let (message, fields) = exception_detail_parts(&detail);
        ProxyException::new(ProxyExceptionInit {
            message,
            error_type: openai_error_type_for(status).to_owned(),
            param,
            code: ExceptionCode::Status(i64::from(status)),
            headers: Headers::new(),
            openai_code: None,
            provider_specific_fields: fields.unwrap_or_default(),
        })
    }
}

fn provider_exception(failure: &EvalRunFailure, redactor: &Redactor) -> ProxyException {
    let metadata = failure.class.metadata();
    let mut provider_headers = Headers::new();
    if let EvalRunCallError::Transport(EvalHttpError::Api(EvalsError::Provider { provider })) =
        &failure.error
        && let Some(headers) = &provider.headers
    {
        provider_headers.extend(headers.iter().cloned());
    }
    let status = metadata.status_code;
    let message = redactor.redact_string(&class_message(&failure.class));
    ProxyException::new(ProxyExceptionInit {
        message: redactor.redact_internal_details(&message),
        error_type: wire_text(&metadata.error_type)
            .unwrap_or_else(|| openai_error_type_for(status).to_owned()),
        param: wire_text(&metadata.param),
        code: ExceptionCode::Status(i64::from(status)),
        headers: allowed_response_headers(&metadata.allowed_response_headers, &provider_headers),
        openai_code: metadata.openai_code,
        provider_specific_fields: BTreeMap::new(),
    })
}

impl Call<'_> {
    pub(super) fn success(
        &self,
        prepared: &PreCallOutput,
        answer: Answer,
        client_model: Option<&str>,
    ) -> Response {
        let Ok((logging, data)) = logging_view(prepared) else {
            return internal_error();
        };
        let hidden = Object::new();
        let mut response = match answer {
            Answer::Created(run) => {
                let Ok(JsonValue::Object(mut body)) = serde_json::to_value(run) else {
                    return internal_error();
                };
                override_model(&mut body, &hidden, &prepared.data, client_model);
                Json(body).into_response()
            }
            Answer::Listed(list) => Json(list).into_response(),
        };
        let mut input = header_input(
            self.view.headers.clone(),
            Some(&prepared.logging.litellm_call_id),
            &hidden,
            &data,
            header_cost(&hidden, &prepared.data),
        );
        input.logging = Some(logging);
        input.version = Some(VERSION.to_owned());
        let timing = self.state.server.config.sections.detailed_timing;
        response
            .headers_mut()
            .extend(custom_headers(&input, timing));
        response
    }

    pub(super) async fn failure(&self, failure: Failure, mut data: Object) -> Response {
        let server = &self.state.server;
        let error = failure.exception(&server.executor.redactor);
        let mut exception = self.after_failure(error, &mut data).await;
        self.failure_headers(&mut exception, &data).await;
        let request = ErrorRequest {
            method: &self.parts.method,
            path: self.parts.uri.path(),
            headers: &self.parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: server.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: server
                .config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
        };
        proxy_exception_response(request, ProxyFailure::Exception(&exception))
    }

    async fn failure_headers(&self, exception: &mut ProxyException, data: &Object) {
        let server = &self.state.server;
        let mut input = header_input(
            self.view.headers.clone(),
            None,
            &Object::new(),
            data,
            Some(JsonValue::from(0_i64)),
        );
        input.version = Some(VERSION.to_owned());
        input.read_timing_from_logging = false;
        let proxy_headers = custom_headers(&input, server.config.sections.detailed_timing);
        exception.headers.extend(lowercased_headers(&proxy_headers));
        let request_headers = data
            .get("proxy_server_request")
            .and_then(|request| request.get("headers"))
            .and_then(JsonValue::as_object)
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                    .collect()
            });
        let extra = response_headers(
            &server.shared.proxy_logging,
            data,
            self.key,
            &JsonValue::Null,
            request_headers.as_ref(),
        )
        .await;
        exception.headers.extend(extra);
        exception
            .headers
            .retain(|name, _| !is_unsafe_header_name(name));
    }

    async fn after_failure(&self, exception: ProxyException, data: &mut Object) -> ProxyException {
        let error = ProxyHookError::Proxy(Box::new(exception.clone()));
        let path = self.parts.uri.path();
        let call = FailureCall {
            request_data: data,
            error: &error,
            auth: self.key,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: self.view.team_id().map(str::to_owned),
                logged_key_metadata: Object::new(),
            },
            error_type: None,
            route: Some(path),
            traceback: None,
            logging: None,
        };
        post_call_failure_hook(&self.state.server.shared.proxy_logging, call)
            .await
            .map_or(exception, |replacement| {
                Failure::Replacement(replacement).exception(&self.state.server.executor.redactor)
            })
    }
}
