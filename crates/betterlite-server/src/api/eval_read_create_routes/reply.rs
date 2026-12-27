use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_openai::evals::types::{Eval, ListEvalsResponse};
use betterlite_openai::openai_base_config::{Headers, Object};

use crate::api::response_tail::{header_cost, header_input, logging_view};
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::step_port::PreCallOutput;
use crate::proxy_logging::state::FailureCall;
use crate::proxy_logging::state::route_hooks::{post_call_failure_hook, update_request_status};
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;

use super::failure::{CallError, http};
use super::{Call, Operation, VERSION};

impl Call<'_> {
    pub(super) async fn success(
        &self,
        prepared: &PreCallOutput,
        body: JsonValue,
    ) -> Result<Response, CallError> {
        let server = &self.routes.server;
        let id = &prepared.logging.litellm_call_id;
        let (log, request) = logging_view(prepared)?;
        let hidden = Object::new();
        let cost = header_cost(&hidden, &prepared.data);
        let mut input = header_input(self.view.headers.clone(), Some(id), &hidden, &request, cost);
        input.logging = Some(log);
        input.version = Some(VERSION.to_owned());
        let mut headers = custom_headers(&input, server.config.sections.detailed_timing);
        let inbound = lowercased_headers(&self.parts.headers);
        self.callback_headers(&prepared.data, &body, &inbound, &mut headers)
            .await;
        // A post-call hook may have replaced the upstream object.
        let response = match self.operation {
            Operation::List => (
                headers,
                Json(serde_json::from_value::<ListEvalsResponse>(body)?),
            )
                .into_response(),
            Operation::Create | Operation::Get => {
                (headers, Json(serde_json::from_value::<Eval>(body)?)).into_response()
            }
        };
        update_request_status(&server.shared.proxy_logging, id, RequestStatus::Success).await;
        Ok(response)
    }

    async fn callback_headers(
        &self,
        data: &Object,
        body: &JsonValue,
        request: &Headers,
        headers: &mut HeaderMap,
    ) {
        let logging = &self.routes.server.shared.proxy_logging;
        let extra = header_hook(logging, data, &self.key, body, Some(request)).await;
        for (name, value) in extra {
            if !is_unsafe_header_name(&name)
                && let Ok(parsed) = HeaderName::try_from(name)
                && let Ok(text) = HeaderValue::from_str(&value)
            {
                headers.insert(parsed, text);
            }
        }
    }

    pub(super) async fn handle_exception(&self, error: CallError, mut data: Object) -> Response {
        let server = &self.routes.server;
        let (raised, exception) = error.into_failure(&server.executor.redactor);
        let path = self.parts.uri.path();
        let call = FailureCall {
            request_data: &mut data,
            error: &raised,
            auth: &self.key,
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
        let replacement = post_call_failure_hook(&server.shared.proxy_logging, call).await;
        let mut answer = replacement.map_or(exception, |failure| {
            http(failure.status, &JsonValue::String(failure.detail))
        });
        answer
            .headers
            .retain(|name, _| !is_unsafe_header_name(name));
        let headers = self.failure_headers(&data).await;
        for (name, value) in &headers {
            if let Ok(text) = value.to_str() {
                answer.headers.insert(name.to_string(), text.to_owned());
            }
        }
        proxy_exception_response(self.error_request(), ProxyFailure::Exception(&answer))
    }

    async fn failure_headers(&self, data: &Object) -> HeaderMap {
        let id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        let mut input = header_input(
            self.view.headers.clone(),
            id,
            &Object::new(),
            data,
            Some(JsonValue::from(0_i64)),
        );
        input.read_timing_from_logging = false;
        input.version = Some(VERSION.to_owned());
        let mut headers =
            custom_headers(&input, self.routes.server.config.sections.detailed_timing);
        let request: Headers = data
            .get("proxy_server_request")
            .and_then(|request| request.get("headers"))
            .and_then(JsonValue::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
            .collect();
        self.callback_headers(data, &JsonValue::Null, &request, &mut headers)
            .await;
        headers
    }

    fn error_request(&self) -> ErrorRequest<'_> {
        let server = &self.routes.server;
        ErrorRequest {
            method: &self.parts.method,
            path: self.parts.uri.path(),
            headers: &self.parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: &server.proxy_diagnostics.notices,
            include_call_id_in_error_body: server
                .config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
        }
    }
}
