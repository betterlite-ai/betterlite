use crate::api::realtime_routes::RealtimeFailure as Failure;
use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object;

use super::{Call, VERSION, input::Encoding};
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::api::vector_file_routes::failure::internal_error;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{KeyHeaderView, LoggingHeaderView};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::failure_hook::{hook::FailureKey, ports::RequestStatus};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::resolve_call_id;
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::proxy_logging::state::{FailureCall, route_hooks};
// ast-grep-ignore: no-long-names - the shared proxy response hook
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as response_headers;
use crate::sse_error_frames::exception_detail_parts;

pub(super) fn hook_error(error: ProxyHookError) -> ProxyException {
    let (status, message) = match error {
        ProxyHookError::Proxy(source) => return *source,
        ProxyHookError::Http { status, detail } => (status, detail),
        ProxyHookError::GuardrailRaised {
            status, message, ..
        } => (status, message),
        other @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => (500, other.to_string()),
    };
    Failure::http(status, message).proxy_exception()
}

impl Call<'_> {
    pub(super) async fn success(
        &self,
        mut value: JsonValue,
        encoding: Option<Encoding>,
        log: (LoggingHeaderView, Object),
        mut data: Object,
    ) -> Response {
        let logged = log.1.get("litellm_call_id").and_then(JsonValue::as_str);
        let id = logged.unwrap_or_default();
        let hidden = value
            .as_object_mut()
            .and_then(|body| body.remove("_hidden_params"))
            .and_then(|params| params.as_object().cloned())
            .unwrap_or_default();
        let proxy = &self.state.server.shared.proxy_logging;
        route_hooks::update_request_status(proxy, id, RequestStatus::Success).await;
        let mut body =
            match route_hooks::post_call_success_hook(proxy, &mut data, self.key, value).await {
                Ok(JsonValue::Object(fields)) => fields,
                Ok(_) => return internal_error(),
                Err(error) => return self.failure(hook_error(error), data, id).await,
            };
        let view = KeyHeaderView::from_key(self.key).unwrap_or_default();
        let mut input = header_input(view, logged, &hidden, &log.1, header_cost(&hidden, &data));
        input.logging = Some(log.0);
        input.version = Some(VERSION.to_owned());
        let response = JsonValue::Object(body.clone());
        let custom = response_headers(proxy, &data, self.key, &response, None).await;
        input.extra.extend(
            custom
                .into_iter()
                .filter(|(name, _)| !is_unsafe_header_name(name))
                .map(|(name, text)| (name, JsonValue::from(text))),
        );
        let headers = custom_headers(&input, self.state.server.config.sections.detailed_timing);
        finish_body(&mut body, &data);
        if let Some(policy) = encoding
            && let Err(error) = policy.apply(&mut body, &hidden)
        {
            let raised = Failure::http(500, error.to_string()).proxy_exception();
            return self.failure(raised, data, id).await;
        }
        (headers, Json(body)).into_response()
    }

    pub(super) async fn denied(&self, error: PreCallError) -> Response {
        let header = self.parts.headers.get("x-litellm-call-id");
        let id = resolve_call_id(header.and_then(|value| value.to_str().ok()));
        let denial = match error.failure {
            PreCallFailure::Proxy(reason) => *reason,
            PreCallFailure::RateLimited(limit) => rate_limited_exception(&limit),
            PreCallFailure::Http { status, detail } => {
                let (message, fields) = exception_detail_parts(&detail);
                let mut raised = Failure::http(status, message).proxy_exception();
                raised.provider_specific_fields = fields.unwrap_or_default();
                raised
            }
        };
        self.failure(denial, error.data, &id).await
    }

    pub(super) async fn rejected(&self, error: DispatchError, data: Object, id: &str) -> Response {
        let DispatchError::Rejected {
            status,
            error_type,
            param,
            message,
            ..
        } = error
        else {
            return internal_error();
        };
        let redactor = &self.state.server.executor.redactor;
        let mut raised =
            Failure::http(status, redactor.redact_internal_details(&message)).proxy_exception();
        raised.error_type = error_type;
        raised.param = param;
        self.failure(raised, data, id).await
    }

    async fn failure(&self, mut err: ProxyException, mut data: Object, id: &str) -> Response {
        let server = &self.state.server;
        let proxy = &server.shared.proxy_logging;
        let path = self.parts.uri.path();
        let error = ProxyHookError::Proxy(Box::new(err.clone()));
        let hook = FailureCall {
            request_data: &mut data,
            error: &error,
            auth: self.key,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: team_id(self.key).map(str::to_owned),
                logged_key_metadata: Object::new(),
            },
            error_type: None,
            route: Some(path),
            traceback: None,
            logging: None,
        };
        if let Some(replacement) = route_hooks::post_call_failure_hook(proxy, hook).await {
            err = Failure::http(replacement.status, replacement.detail).proxy_exception();
        }

        let view = KeyHeaderView::from_key(self.key).unwrap_or_default();
        let cost = Some(JsonValue::from(0_i64));
        let mut input = header_input(view, Some(id), &Object::new(), &data, cost);
        input.read_timing_from_logging = false;
        input.version = Some(VERSION.to_owned());
        let headers = custom_headers(&input, server.config.sections.detailed_timing);
        err.headers.extend(lowercased_headers(&headers));
        let extra = response_headers(proxy, &data, self.key, &JsonValue::Null, None).await;
        err.headers.extend(extra);
        err.headers.retain(|name, _| !is_unsafe_header_name(name));
        self.render(&err)
    }

    fn render(&self, raised: &ProxyException) -> Response {
        let server = &self.state.server;
        let settings = &server.config.sections.error_body_call_id;
        let request = ErrorRequest {
            method: &self.parts.method,
            path: self.parts.uri.path(),
            headers: &self.parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: server.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: settings.include_call_id_in_error_body,
        };
        proxy_exception_response(request, ProxyFailure::Exception(raised))
    }
}
