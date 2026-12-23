use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderMap, StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response, Sse, sse::Event};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_error::error::ErrorClass;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_http::interactions::streaming::AsyncStreamingConfig;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use futures_util::{StreamExt as _, stream};
use serde::Serialize;

use super::VERSION;
use super::calls::Failure;
use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::realtime_routes::RealtimeFailure;
use crate::api::response_tail::{header_cost, header_input};
use crate::api::vector_store_routes::projection::wire_text;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{KeyHeaderView, LoggingHeaderView};
use crate::error_body::json_error;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::resolve_call_id;
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::sse_error_frames::exception_detail_parts;
use crate::state::ServerState;

mod tests;

pub(super) struct Answer {
    response: Response,
    hidden: Object,
}

impl Answer {
    pub(super) fn json<T>(
        value: &T,
        params: &InteractionObject,
        model: Option<(&str, &JsonObject)>,
    ) -> Result<Self, Failure>
    where
        T: Serialize,
    {
        let mut body: Object = serde_json::from_value(serde_json::to_value(value)?)?;
        body.remove("_hidden_params");
        let hidden = serde_json::from_value(serde_json::to_value(params)?)?;
        if let Some((name, kwargs)) = model {
            let mut data = Object::new();
            let metadata = ["metadata", "litellm_metadata"]
                .into_iter()
                .filter_map(|key| kwargs.get_key_value(key));
            for (key, bucket) in metadata {
                data.insert(key.clone(), serde_json::to_value(bucket)?);
            }
            override_model(&mut body, &hidden, &data, Some(name));
        }
        Ok(Self {
            response: Json(body).into_response(),
            hidden,
        })
    }

    pub(super) fn stream(
        iterator: <GoogleInteractionsConfig as AsyncStreamingConfig>::AsyncStream,
    ) -> Result<Self, Failure> {
        let params = &iterator.base.hidden_params;
        let mut hidden = Object::new();
        hidden.insert(
            "api_base".to_owned(),
            serde_json::to_value(&params.api_base)?,
        );
        if let Some(id) = &params.model_id {
            hidden.insert("model_id".to_owned(), JsonValue::from(id.as_str()));
        }
        hidden.insert(
            "additional_headers".to_owned(),
            serde_json::to_value(&params.additional_headers)?,
        );
        let chunks = iterator.into_stream().map(|chunk| {
            let item = chunk.map_err(axum::Error::new)?;
            let mut fields: Object =
                serde_json::from_value(serde_json::to_value(item).map_err(axum::Error::new)?)
                    .map_err(axum::Error::new)?;
            fields.retain(|name, value| name != "_hidden_params" && !value.is_null());
            Event::default().json_data(fields)
        });
        let done = stream::once(async { Ok(Event::default().data("[DONE]")) });
        Ok(Self {
            response: Sse::new(chunks.chain(done)).into_response(),
            hidden,
        })
    }
}

pub(super) struct Reply<'call> {
    pub(super) server: &'call ServerState,
    pub(super) parts: &'call Parts,
    pub(super) key: KeyHeaderView,
    pub(super) id: String,
    pub(super) data: Object,
    pub(super) log: Option<LoggingHeaderView>,
}

impl Reply<'_> {
    fn headers(&self, hidden: &Object, success: bool) -> HeaderMap {
        let cost = if success {
            header_cost(hidden, &self.data)
        } else {
            Some(JsonValue::from(0_i64))
        };
        let mut input = header_input(self.key.clone(), Some(&self.id), hidden, &self.data, cost);
        input.version = Some(VERSION.to_owned());
        input.logging.clone_from(&self.log);
        input.read_timing_from_logging = success;
        custom_headers(&input, self.server.config.sections.detailed_timing)
    }

    pub(super) fn success(&self, mut answer: Answer) -> Response {
        answer
            .response
            .headers_mut()
            .extend(self.headers(&answer.hidden, true));
        answer.response
    }

    pub(super) fn exception(&self, mut raised: ProxyException) -> Response {
        let headers = self.headers(&Object::new(), false);
        raised.headers.extend(lowercased_headers(&headers));
        raised
            .headers
            .retain(|name, _| !is_unsafe_header_name(name));
        let settings = &self.server.config.sections.error_body_call_id;
        let request = ErrorRequest {
            method: &self.parts.method,
            path: self.parts.uri.path(),
            headers: &self.parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: &self.server.proxy_diagnostics.notices,
            include_call_id_in_error_body: settings.include_call_id_in_error_body,
        };
        proxy_exception_response(request, ProxyFailure::Exception(&raised))
    }
}

pub(super) fn denied(
    server: &ServerState,
    key: KeyHeaderView,
    parts: &Parts,
    error: PreCallError,
) -> Response {
    let raised = match error.failure {
        PreCallFailure::Proxy(reason) => *reason,
        PreCallFailure::RateLimited(limit) => rate_limited_exception(&limit),
        PreCallFailure::Http { status, detail } => {
            let (message, fields) = exception_detail_parts(&detail);
            let mut exception = RealtimeFailure::http(status, message).proxy_exception();
            exception.provider_specific_fields = fields.unwrap_or_default();
            exception
        }
    };
    let id = resolve_call_id(
        parts
            .headers
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
    );
    Reply {
        server,
        parts,
        key,
        id,
        data: error.data,
        log: None,
    }
    .exception(raised)
}

pub(super) fn reserved(field: &str) -> Response {
    let message = format!("{field} is reserved for interaction server configuration");
    json_error(
        StatusCode::BAD_REQUEST,
        &message,
        "invalid_request_error",
        "400",
    )
}

impl Failure {
    pub(super) fn raised(&self) -> ProxyException {
        match self {
            Self::Create(error) => provider(&error.class),
            Self::Get(error) => provider(&error.class),
            Self::Cancel(error) => provider(&error.class),
            Self::Delete(error) => provider(&error.class),
            Self::Argument(error) => field(&error.path().to_string()),
            Self::Timeout(_) => field("timeout"),
            Self::Bridge | Self::Response(_) => {
                RealtimeFailure::internal(self.to_string()).proxy_exception()
            }
        }
    }
}

fn field(name: &str) -> ProxyException {
    let mut error =
        RealtimeFailure::http(400, format!("invalid interaction field {name}")).proxy_exception();
    error.param = Some(name.to_owned());
    error
}

fn provider(class: &ErrorClass) -> ProxyException {
    let metadata = class.metadata();
    let status = match metadata.status_code {
        valid @ 400..=599 => valid,
        _ => 500,
    };
    ProxyException::new(ProxyExceptionInit {
        message: "the interaction provider could not complete the request".to_owned(),
        error_type: wire_text(&metadata.error_type)
            .unwrap_or_else(|| openai_error_type_for(status).to_owned()),
        param: wire_text(&metadata.param),
        code: ExceptionCode::Status(i64::from(status)),
        headers: metadata.allowed_response_headers,
        openai_code: metadata.openai_code,
        provider_specific_fields: BTreeMap::new(),
    })
}
