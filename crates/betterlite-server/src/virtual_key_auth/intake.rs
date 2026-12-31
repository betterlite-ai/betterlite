use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::auth::request_body_safety::request_object;
use crate::request_body::read_request_body;
use crate::routes::chat::call_hooks::failure::exception;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::request::Parts;
use betterlite_auth::auth_errors::request_state::{
    BodyReadError, BodySource, PathParamsError, RequestState, StateRejected,
};
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_config::sections::deployment_request_params::collection_limits::{
    Layout, check_collections,
};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{RequestBodyError, RequestBodyInput};
use betterlite_core::api::request_destination::parameters::populate_request_parameters;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

pub(crate) type Headers = BTreeMap<String, String>;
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
        if let Some(socket) = self.parts.extensions.get::<WebSocketBody>() {
            return Ok(JsonObject::from([(
                "model".to_owned(),
                Json::Text(socket.model.clone()),
            )]));
        }
        text_collections(self.parts.uri.path(), self.bytes)?;
        let input = RequestBodyInput {
            method: self.parts.method.to_string(),
            route_path: self.parts.uri.path().to_owned(),
            headers: lowercased_headers(&self.parts.headers),
            query_params: BTreeMap::new(),
            body: self.bytes.to_vec(),
            client_requested_model: None,
            cached_body: None,
            form_fields: None,
        };
        let parsed = match read_request_body(
            &input,
            &self.state.config.sections.request_body,
            &ApiLimits::default(),
        ) {
            Ok(parsed) => parsed,
            // B750 hands the form's request.form() fields to the auth path, so a broken one is no body error
            Err(RequestBodyError::UndecodedForm | RequestBodyError::InvalidFormMetadata) => {
                let content_type = input.headers.get("content-type").map_or("", String::as_str);
                return Ok(request_object(self.bytes, content_type).unwrap_or_default());
            }
            Err(error) => return Err(BodyReadError::Proxy(Box::new(parse_exception(&error)))),
        };
        serde_json::to_vec(&parsed.body)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|_error| BodyReadError::Unreadable)
    }
    fn populate_path_params(&self, body: JsonObject) -> Result<JsonObject, PathParamsError> {
        if self.parts.extensions.get::<WebSocketBody>().is_none() {
            return Ok(body);
        }
        let uri = &self.parts.uri;
        let path_params = populate_request_parameters(
            &JsonObject::new(),
            &JsonObject::new(),
            &IndexMap::new(),
            uri.path(),
        );
        let mut populated = body;
        for (name, value) in decode_query(uri.query().unwrap_or_default()) {
            // LiteLLM lets the path-derived vector_store_ids list replace a scalar query value.
            if name == "vector_store_ids" && path_params.contains_key(&name) {
                continue;
            }
            populated
                .entry(name)
                .or_insert_with(|| Json::Text(value.expose_secret().to_owned()));
        }
        for (name, value) in path_params {
            populated.entry(name).or_insert(value);
        }
        Ok(populated)
    }
}

fn decode_query(raw: &str) -> IndexMap<String, SecretString> {
    form_urlencoded::parse(raw.as_bytes())
        .map(|(name, value)| (name.into_owned(), SecretString::from(value.into_owned())))
        .collect()
}

// the four text completion routes count their collections on the raw bytes, before the reader decodes them
fn text_collections(path: &str, bytes: &Bytes) -> Result<(), BodyReadError> {
    let segments: Vec<&str> = path.split('/').collect();
    let text = matches!(
        segments.as_slice(),
        ["", "completions"]
            | ["", "v1", "completions"]
            | ["", "engines", _, "completions"]
            | ["", "openai", "deployments", _, "completions"]
    );
    if !text {
        return Ok(());
    }
    check_collections(bytes, Layout::Body)
        .map_err(|error| BodyReadError::Proxy(Box::new(exception(error.to_string(), 400))))
}

fn parse_exception(error: &RequestBodyError) -> ProxyException {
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
