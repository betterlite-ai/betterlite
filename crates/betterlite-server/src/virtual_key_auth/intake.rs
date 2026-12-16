use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::auth::request_body_safety::request_object;
use crate::request_body::read_request_body;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::request::Parts;
use betterlite_auth::auth_errors::request_state::{
    BodyReadError, BodySource, PathParamsError, RequestState, StateRejected,
};
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{RequestBodyError, RequestBodyInput};
use betterlite_core::api::request_destination::parameters::populate_request_parameters;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

const QUERY_CREDENTIAL_PATTERNS: [&str; 7] = [
    "apikey",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "clientsecret",
    "passwd",
    "sig",
];
const MAX_QUERY_JSON_DEPTH: usize = 16;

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
        let mut masker = SensitiveDataMasker::default();
        masker.non_sensitive_overrides.clear();
        masker
            .sensitive_patterns
            .extend(QUERY_CREDENTIAL_PATTERNS.map(str::to_owned));
        // Safety checks need the field names, but deferred bodies and failures can be printed.
        let query = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .map(|(name, value)| {
                let field = if sensitive_query_key(&masker, name.as_ref()) {
                    REDACTED.to_owned()
                } else {
                    masked_json_text(&masker, value.as_ref(), 0)
                };
                (name.into_owned(), field)
            })
            .collect();
        Ok(populate_request_parameters(
            &body,
            &JsonObject::new(),
            &query,
            uri.path(),
        ))
    }
}

fn sensitive_query_key(masker: &SensitiveDataMasker, name: &str) -> bool {
    if masker.is_sensitive_key(name, &[]) {
        return true;
    }
    name.split(|character: char| matches!(character, '[' | ']' | '.'))
        .any(|part| masker.is_sensitive_key(part, &[]))
}

fn masked_json_text(masker: &SensitiveDataMasker, text: &str, depth: usize) -> String {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return text.to_owned();
    }
    if depth >= MAX_QUERY_JSON_DEPTH {
        return REDACTED.to_owned();
    }
    let Ok(parsed) = serde_json::from_str::<Json>(text) else {
        return text.to_owned();
    };
    if !matches!(&parsed, Json::Object(_) | Json::List(_)) {
        return text.to_owned();
    }
    let masked = masked_json(masker, &parsed, depth.saturating_add(1));
    if masked == parsed {
        return text.to_owned();
    }
    serde_json::to_string(&masked).unwrap_or_else(|_error| REDACTED.to_owned())
}

fn masked_json(masker: &SensitiveDataMasker, value: &Json, depth: usize) -> Json {
    if depth > MAX_QUERY_JSON_DEPTH {
        return Json::Text(REDACTED.to_owned());
    }
    match value {
        Json::Null => Json::Null,
        Json::Bool(flag) => Json::Bool(*flag),
        Json::Number(number) => Json::Number(number.clone()),
        Json::Text(text) => Json::Text(masked_json_text(masker, text, depth)),
        Json::List(items) => Json::List(
            items
                .iter()
                .map(|item| masked_json(masker, item, depth.saturating_add(1)))
                .collect(),
        ),
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), masked_json_field(masker, key, value, depth)))
                .collect(),
        ),
    }
}

fn masked_json_field(masker: &SensitiveDataMasker, key: &str, value: &Json, depth: usize) -> Json {
    if masker.is_sensitive_key(key, &[]) {
        return Json::Text(REDACTED.to_owned());
    }
    masked_json(masker, value, depth.saturating_add(1))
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
