use std::collections::BTreeMap;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::request::Parts;
use betterlite_auth::auth_errors::request_state::{
    BodyReadError, BodySource, PathParamsError, RequestState, StateRejected,
};
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};

use crate::api::request_body::read_request_body;
use crate::state::ServerState;

// The header names the credential selectors read are lowercase, so the map is keyed that way.
pub(crate) type Headers = BTreeMap<String, String>;

// request.state.litellm_received_at and request.state.parent_otel_span, the two facts B757 stamps before the body.
#[derive(Clone, Default)]
pub(crate) struct Received {
    pub at: Option<DateTime<Utc>>,
    pub span: Option<ParentOtelSpan>,
}

impl RequestState for Received {
    fn received_at(&self) -> Option<DateTime<Utc>> {
        self.at
    }

    fn set_received_at(&mut self, at: DateTime<Utc>) -> Result<(), StateRejected> {
        self.at = Some(at);
        Ok(())
    }

    fn has_parent_span(&self) -> bool {
        self.span.is_some()
    }

    fn set_parent_span(&mut self, span: ParentOtelSpan) {
        self.span = Some(span);
    }
}

// The buffered bytes stand in for the request stream the deferred reader consumes.
pub(crate) struct Source<'request> {
    pub parts: &'request Parts,
    pub bytes: &'request Bytes,
    pub state: &'request ServerState,
}

#[async_trait]
impl BodySource for Source<'_> {
    fn is_opaque_audio(&self) -> bool {
        false
    }

    fn cache_parsed_body(&mut self, _body: JsonObject) {}

    async fn read_body(&mut self) -> Result<JsonObject, BodyReadError> {
        let parsed = read_request_body(
            &request_body_input(self.parts, self.bytes),
            &self.state.config.sections.request_body,
            &ApiLimits::default(),
        )
        .map_err(|error| BodyReadError::Proxy(Box::new(parse_exception(&error))))?;
        // the auth side reads the request_data dict, whose wire shape is the core parser's object
        serde_json::to_vec(&parsed.body)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|_error| BodyReadError::Unreadable)
    }

    fn populate_path_params(&self, body: JsonObject) -> Result<JsonObject, PathParamsError> {
        Ok(body)
    }
}

fn request_body_input(parts: &Parts, bytes: &Bytes) -> RequestBodyInput {
    RequestBodyInput {
        method: parts.method.to_string(),
        route_path: parts.uri.path().to_owned(),
        headers: headers(parts),
        body: bytes.to_vec(),
        query_params: BTreeMap::new(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}

// _read_request_body's ProxyException: the 400 the deferred-parse path rethrows after identity is resolved.
fn parse_exception(error: &betterlite_core::api::request_body::RequestBodyError) -> ProxyException {
    let facts = error.facts();
    ProxyException::new(ProxyExceptionInit {
        message: error.to_string(),
        error_type: facts.error_type.to_owned(),
        param: Some(facts.param.to_owned()),
        code: ExceptionCode::Text(facts.code.to_owned()),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// LiteLLM decodes header bytes as latin-1 and keeps the first value per name.
pub(crate) fn headers(parts: &Parts) -> Headers {
    let mut result = Headers::new();
    for (name, value) in &parts.headers {
        result.entry(name.to_string()).or_insert_with(|| {
            value
                .as_bytes()
                .iter()
                .map(|byte| char::from(*byte))
                .collect()
        });
    }
    result
}
