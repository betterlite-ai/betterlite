use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_content_route::ErrorEnvelope;
use betterlite_core::api::file_credentials::hints::ModelHints;
use betterlite_core::api::file_credentials::routing::AuthorizedCredentialsError;
use betterlite_core::api::model_credentials::CredentialLookupError;
use betterlite_core::api::request_body::JsonObject as RequestObject;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;

use super::super::reply::exception_envelope;
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::pre_call::failure::PreCallFailure;

// LiteLLM starts the content handler from the path id alone
#[must_use]
pub(super) fn initial_data(file_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    data.insert(
        String::from("file_id"),
        JsonValue::String(file_id.to_owned()),
    );
    data
}

// the pre-call step works on serde_json values and the routing layer on decisions' Json
#[must_use]
pub(super) fn json_map(object: &JsonObject) -> JsonMap {
    object
        .iter()
        .map(|(name, value)| (name.clone(), json_value(value)))
        .collect()
}

#[must_use]
pub(super) fn decision_map(map: &JsonMap) -> JsonObject {
    map.iter()
        .map(|(name, value)| (name.clone(), decision(value)))
        .collect()
}

fn json_value(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), json_value(field)))
                .collect(),
        ),
    }
}

fn decision(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(decision).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), decision(field)))
                .collect(),
        ),
    }
}

// extract_model_from_sources' three request hints: the body's model, then the query, then the header
#[must_use]
pub(super) fn model_hints(parts: &Parts, body: &RequestObject) -> ModelHints {
    ModelHints {
        body: body
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        query: query_value(parts.uri.query(), "model"),
        header: header_text(parts, "x-litellm-model"),
    }
}

#[must_use]
pub(super) fn query_value(query: Option<&str>, name: &str) -> Option<String> {
    query_parameters(query).shift_remove(name)
}

#[must_use]
pub(super) fn header_text(parts: &Parts, name: &str) -> Option<String> {
    parts
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// the handler's except block turns each routing failure back into its status, type, param and message
#[must_use]
pub(super) fn routing_envelope(
    error: &AuthorizedCredentialsError<ProxyException, ProxyException>,
) -> ErrorEnvelope {
    match error {
        AuthorizedCredentialsError::Unauthorized(exception) => exception_envelope(exception),
        AuthorizedCredentialsError::Credentials(source) => credential_envelope(source),
    }
}

fn credential_envelope(source: &CredentialLookupError<ProxyException>) -> ErrorEnvelope {
    match source {
        CredentialLookupError::Source { source, .. } => exception_envelope(source),
        CredentialLookupError::RouterMissing | CredentialLookupError::ModelNotFound(_) => {
            let status = source.status().unwrap_or(500);
            let detail = source.detail_error().unwrap_or_default();
            ErrorEnvelope::new(
                status,
                format!("{{'error': '{detail}'}}"),
                error_type(status),
            )
        }
    }
}

fn error_type(status: u16) -> String {
    betterlite_error::proxy_exception::openai_error_type_for(status).to_owned()
}

#[must_use]
pub(super) fn pre_call_envelope(failure: &PreCallFailure) -> ErrorEnvelope {
    match failure {
        PreCallFailure::Proxy(exception) => exception_envelope(exception),
        PreCallFailure::RateLimited(error) => ErrorEnvelope {
            status: 429,
            message: error.message.clone(),
            error_type: String::from("rate_limit_error"),
            param: None,
            code: String::from("429"),
        },
        PreCallFailure::Http { status, detail } => {
            ErrorEnvelope::new(*status, detail_text(detail), error_type(*status))
        }
    }
}

fn detail_text(detail: &JsonValue) -> String {
    detail
        .as_str()
        .map_or_else(|| detail.to_string(), str::to_owned)
}

// apply_team_provider_credentials expands through the model list without any provider endpoint catalogue
pub(super) struct NoProviders;

impl ProviderModels for NoProviders {
    fn valid_models(
        &self,
        _provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        None
    }
}

#[must_use]
pub(super) fn team_expansion<'context>(
    providers: &'context NoProviders,
    credentials: &'context CredentialSnapshot,
) -> ExpansionContext<'context> {
    ExpansionContext {
        providers,
        credentials,
        deployments: None,
    }
}
