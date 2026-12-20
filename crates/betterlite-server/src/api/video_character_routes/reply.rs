use std::collections::BTreeMap;

use axum::response::{IntoResponse as _, Response};
use axum::{Json, http::HeaderMap};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::openai_base_config::Object;

use super::input::Encoding;
use super::{Call, VERSION};
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::api::vector_file_routes::failure::internal_error;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{KeyHeaderView, LoggingHeaderView};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::resolve_call_id;
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::proxy_logging::state::{FailureCall, route_hooks};
// ast-grep-ignore: no-long-names - the shared proxy response hook
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as response_headers;
use crate::sse_error_frames::exception_detail_parts;

fn exception(status: u16, message: String) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        code: ExceptionCode::Status(i64::from(status)),
        param: None,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn hook_error(error: ProxyHookError) -> ProxyException {
    match error {
        ProxyHookError::Proxy(source) => *source,
        ProxyHookError::Http { status, detail } => exception(status, detail),
        ProxyHookError::GuardrailRaised {
            status, message, ..
        } => exception(status, message),
        other @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => exception(500, other.to_string()),
    }
}

impl Call<'_> {
    pub(super) async fn success(
        &self,
        mut value: JsonValue,
        encoding: Option<Encoding>,
        log: (LoggingHeaderView, Object),
        mut data: Object,
    ) -> Response {
        let logged_id = log.1.get("litellm_call_id").and_then(JsonValue::as_str);
        let id = logged_id.unwrap_or_default();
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
        let headers = self.headers(&body, &data, &hidden, &log).await;
        finish_body(&mut body, &data);
        if let Some(policy) = encoding
            && let Err(error) = policy.apply(&mut body, &hidden)
        {
            return self
                .failure(exception(500, error.to_string()), data, id)
                .await;
        }
        (headers, Json(body)).into_response()
    }

    async fn headers(
        &self,
        body: &Object,
        data: &Object,
        hidden: &Object,
        log: &(LoggingHeaderView, Object),
    ) -> HeaderMap {
        let proxy = &self.state.server.shared.proxy_logging;
        let id = log.1.get("litellm_call_id").and_then(JsonValue::as_str);
        let view = KeyHeaderView::from_key(self.key).unwrap_or_default();
        let mut input = header_input(view, id, hidden, &log.1, header_cost(hidden, data));
        input.logging = Some(log.0.clone());
        input.version = Some(VERSION.to_owned());
        let custom = response_headers(
            proxy,
            data,
            self.key,
            &JsonValue::Object(body.clone()),
            None,
        )
        .await;
        input.extra.extend(
            custom
                .into_iter()
                .filter(|(name, _)| !is_unsafe_header_name(name))
                .map(|(name, value)| (name, JsonValue::from(value))),
        );
        custom_headers(&input, self.state.server.config.sections.detailed_timing)
    }

    pub(super) async fn denied(&self, error: PreCallError) -> Response {
        let id = resolve_call_id(
            self.parts
                .headers
                .get("x-litellm-call-id")
                .and_then(|header| header.to_str().ok()),
        );
        let denial = match error.failure {
            PreCallFailure::Proxy(reason) => *reason,
            PreCallFailure::RateLimited(limit) => rate_limited_exception(&limit),
            PreCallFailure::Http { status, detail } => {
                let (message, fields) = exception_detail_parts(&detail);
                let mut raised = exception(status, message);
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
        let mut raised = exception(status, redactor.redact_internal_details(&message));
        raised.error_type = error_type;
        raised.param = param;
        self.failure(raised, data, id).await
    }

    async fn failure(&self, mut raised: ProxyException, mut data: Object, id: &str) -> Response {
        let server = &self.state.server;
        let proxy = &server.shared.proxy_logging;
        let path = self.parts.uri.path();
        let error = ProxyHookError::Proxy(Box::new(raised.clone()));
        let hook = FailureCall {
            auth: self.key,
            error: &error,
            request_data: &mut data,
            route: Some(path),
            error_type: None,
            logging: None,
            traceback: None,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: team_id(self.key).map(str::to_owned),
                logged_key_metadata: Object::new(),
            },
        };
        if let Some(replacement) = route_hooks::post_call_failure_hook(proxy, hook).await {
            raised = exception(replacement.status, replacement.detail);
        }
        self.error_response(raised, &data, id).await
    }

    async fn error_response(
        &self,
        mut raised: ProxyException,
        data: &Object,
        id: &str,
    ) -> Response {
        let server = &self.state.server;
        let proxy = &server.shared.proxy_logging;
        let view = KeyHeaderView::from_key(self.key).unwrap_or_default();
        let mut input = header_input(
            view,
            Some(id),
            &Object::new(),
            data,
            Some(JsonValue::from(0_i64)),
        );
        input.read_timing_from_logging = false;
        input.version = Some(VERSION.to_owned());
        raised.headers.extend(lowercased_headers(&custom_headers(
            &input,
            server.config.sections.detailed_timing,
        )));
        raised
            .headers
            .extend(response_headers(proxy, data, self.key, &JsonValue::Null, None).await);
        raised
            .headers
            .retain(|name, _| !is_unsafe_header_name(name));
        self.render(&raised)
    }

    fn render(&self, raised: &ProxyException) -> Response {
        let server = &self.state.server;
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
        proxy_exception_response(request, ProxyFailure::Exception(raised))
    }
}
