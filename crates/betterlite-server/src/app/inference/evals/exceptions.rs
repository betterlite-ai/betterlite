use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_get_update::error::EvalsGetUpdateError;
use betterlite_core::api::eval_http::error::EvalHttpError;
use betterlite_core::api::eval_lifecycle::error::EvalLifecycleError;
use betterlite_core::api::eval_run_lifecycle::error::{EvalRunError, EvalRunFailure};
use betterlite_error::envelope::{WireField, allowed_response_headers, is_unsafe_header_name};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::evals::error::EvalsError;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_redact::secret::Redactor;

use crate::api::eval_mutation_routes::{EvalExceptions, Failure, FailureCall};
use crate::api::eval_run_lifecycle_routes::RunFailure;
use crate::api::response_tail::header_input;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::proxy_logging::state::FailureCall as HookCall;
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;
use crate::sse_error_frames::exception_detail_parts;
use crate::state::ServerState;

#[async_trait]
impl EvalExceptions for ServerState {
    async fn handle_llm_api_exception(&self, failure: Failure, call: FailureCall<'_>) -> Response {
        let exception = translate(failure, &self.executor.redactor);
        self.answer_eval_error(exception, call).await
    }
}

impl ServerState {
    pub(crate) async fn handle_run_failure(
        &self,
        failure: RunFailure,
        call: FailureCall<'_>,
    ) -> Response {
        match failure {
            RunFailure::Common(error) => self.handle_llm_api_exception(*error, call).await,
            RunFailure::Operation(error) => {
                let exception = run_error(&error, &self.executor.redactor);
                self.answer_eval_error(exception, call).await
            }
        }
    }

    async fn answer_eval_error(
        &self,
        mut exception: ProxyException,
        call: FailureCall<'_>,
    ) -> Response {
        let path = call.request.uri.path();
        let raised = ProxyHookError::Proxy(Box::new(exception.clone()));
        let hook = HookCall {
            request_data: call.data,
            error: &raised,
            auth: call.key,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: team_id(call.key).map(str::to_owned),
                logged_key_metadata: Object::new(),
            },
            error_type: None,
            route: Some(path),
            traceback: None,
            logging: None,
        };
        if let Some(replacement) = post_call_failure_hook(call.proxy_logging, hook).await {
            let detail = JsonValue::String(replacement.detail);
            exception = http(replacement.status, &detail, None);
        }
        let sections = &self.config.sections;
        attach_headers(&call, &mut exception, sections.detailed_timing).await;
        let request = ErrorRequest {
            method: &call.request.method,
            path,
            headers: &call.request.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: &self.proxy_diagnostics.notices,
            include_call_id_in_error_body: sections
                .error_body_call_id
                .include_call_id_in_error_body,
        };
        proxy_exception_response(request, ProxyFailure::Exception(&exception))
    }
}

async fn attach_headers(
    call: &FailureCall<'_>,
    error: &mut ProxyException,
    detailed: DetailedTiming,
) {
    if let Ok(view) = KeyHeaderView::from_key(call.key) {
        let id = call
            .logging
            .as_ref()
            .map(|log| log.litellm_call_id.as_str());
        let mut input = header_input(
            view,
            id,
            &Object::new(),
            call.data,
            Some(JsonValue::from(0_i64)),
        );
        input.read_timing_from_logging = false;
        input.version = Some(call.version.to_owned());
        let headers = custom_headers(&input, detailed);
        error.headers.extend(lowercased_headers(&headers));
    }
    let snapshot = call
        .data
        .get("proxy_server_request")
        .and_then(|request| request.get("headers"))
        .and_then(|headers| serde_json::from_value::<Headers>(headers.clone()).ok());
    let extra = header_hook(
        call.proxy_logging,
        call.data,
        call.key,
        &JsonValue::Null,
        snapshot.as_ref(),
    )
    .await;
    error.headers.extend(extra);
    error.headers.retain(|name, _| !is_unsafe_header_name(name));
}

fn translate(failure: Failure, redactor: &Redactor) -> ProxyException {
    let invalid = |field: String| {
        let detail = JsonValue::from(format!("Invalid eval field {field}"));
        http(400, &detail, Some(field))
    };
    match failure {
        Failure::PreCall(PreCallFailure::Http { status, detail }) => http(status, &detail, None),
        Failure::PreCall(PreCallFailure::Proxy(error)) => *error,
        Failure::PreCall(PreCallFailure::RateLimited(limit)) => rate_limited_exception(&limit),
        Failure::Route(error) => {
            let detail = error
                .http_detail()
                .unwrap_or_else(|| JsonValue::from(error.to_string()));
            http(error.status(), &detail, None)
        }
        Failure::BadArguments(error) => invalid(error.path().to_string()),
        Failure::Timeout(_) => invalid("timeout".to_owned()),
        Failure::Key(_) | Failure::Logging(_) => {
            http(500, &JsonValue::from("Eval processing failed"), None)
        }
        Failure::Update(error) => {
            let mut answer = sdk_error(&error.class, redactor);
            if let EvalsGetUpdateError::Handler(cause) = &error.error {
                provider_headers(&mut answer, cause);
            }
            answer
        }
        Failure::Lifecycle(error) => {
            let mut answer = sdk_error(&error.class, redactor);
            if let EvalLifecycleError::Handler(cause) = &error.error {
                provider_headers(&mut answer, cause);
            }
            answer
        }
    }
}

fn http(status: u16, detail: &JsonValue, param: Option<String>) -> ProxyException {
    let (message, fields) = exception_detail_parts(detail);
    ProxyException::new(ProxyExceptionInit {
        code: ExceptionCode::Status(i64::from(status)),
        error_type: openai_error_type_for(status).to_owned(),
        message,
        param,
        provider_specific_fields: fields.unwrap_or_default(),
        headers: Headers::new(),
        openai_code: None,
    })
}

pub(super) fn sdk_error(class: &ErrorClass, redactor: &Redactor) -> ProxyException {
    let metadata = class.metadata();
    let text = |value| match value {
        WireField::Text(name) if name != "None" => Some(name),
        WireField::Text(_) | WireField::Missing(_) | WireField::Null => None,
    };
    let message = redactor.redact_string(&class_message(class));
    let mut result = http(
        metadata.status_code,
        &JsonValue::String(redactor.redact_internal_details(&message)),
        text(metadata.param),
    );
    if let Some(kind) = text(metadata.error_type) {
        result.error_type = kind;
    }
    result.openai_code = metadata.openai_code;
    result.headers = metadata.allowed_response_headers;
    result
}

fn run_error(failure: &EvalRunFailure, redactor: &Redactor) -> ProxyException {
    let mut answer = sdk_error(&failure.class, redactor);
    // LiteLLM wraps a provider lookup ValueError as APIConnectionError at the proxy.
    if matches!(
        failure.error,
        EvalRunError::Unsupported { .. } | EvalRunError::UnknownProvider { .. }
    ) {
        return http(500, &JsonValue::String(answer.message), None);
    }
    if let EvalRunError::Handler(cause) = &failure.error {
        provider_headers(&mut answer, cause);
    }
    answer
}

fn provider_headers(answer: &mut ProxyException, cause: &EvalHttpError) {
    let EvalHttpError::Api(EvalsError::Provider { provider }) = cause else {
        return;
    };
    if let Some(headers) = &provider.headers {
        let received = headers.iter().cloned().collect();
        answer.headers = allowed_response_headers(&answer.headers, &received);
    }
}
