use std::collections::BTreeMap;

use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_headers::HeaderAuth;
use betterlite_core::api::request_headers::backend_call::{
    BackendCallArguments, backend_call_arguments,
};
use betterlite_core::api::request_headers::cleaning::clean_headers;
use betterlite_core::api::request_headers::error::RequestHeadersError;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use serde::Deserialize as _;

use super::{FailureReply, error_response};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::auth::auth_headers::lowercased_headers;
use crate::messages_call::MessagesCallError;
use crate::messages_call::steps::mock_params_disallowed;
use crate::sse_error_frames::{ErrorFields, exception_detail_parts};

pub(super) fn admit(
    reply: &FailureReply<'_>,
    request: &Parts,
    data: &mut Object,
) -> Result<(), Box<Response>> {
    let config = &reply.state.server.config;
    if let Err(error) = apply(config, reply.key, &request.headers, data) {
        let failure = ProviderFailure::status(error.facts().status, error.to_string());
        return Err(Box::new(error_response(
            reply,
            request,
            &failure,
            &BTreeMap::new(),
            ErrorFields::new(),
        )));
    }
    let allowed = config.sections.mock_testing_params.allowed;
    if let Err(error) = mock_params_disallowed(data, allowed) {
        let failure = MessagesCallError::Steps(error);
        let (message, fields) = exception_detail_parts(&failure.http_detail().unwrap_or_default());
        return Err(Box::new(error_response(
            reply,
            request,
            &ProviderFailure::status(failure.status(), message),
            &BTreeMap::new(),
            fields.unwrap_or_default(),
        )));
    }
    Ok(())
}

pub(in crate::api::vector_search_routes) fn apply(
    config: &Config,
    key: &UserAPIKeyAuth,
    headers: &HeaderMap,
    data: &mut Object,
) -> Result<(), RequestIntakeError> {
    let intake = &config.sections.request_intake;
    let settings = &config.sections.request_headers;
    let auth = HeaderAuth {
        litellm_key_header_name: intake.litellm_key_header_name.clone(),
        forward_provider_auth: intake.forwarding.general || intake.forwarding.module,
        authenticated_with_header: ["x-litellm-api-key", "authorization", "x-api-key"]
            .into_iter()
            .find(|name| headers.contains_key(*name))
            .map(str::to_owned),
    };
    let raw = lowercased_headers(headers).into_iter().collect();
    let forwarded = clean_headers(&raw, &auth);
    let mut principal = PrincipalFacts::default();
    if settings.add_user_information {
        let mut encoded =
            serde_json::to_value(key).map_err(|source| RequestHeadersError::Encode { source })?;
        if let JsonValue::Object(fields) = &mut encoded {
            fields.retain(|_name, value| !value.is_null());
        }
        principal = serde_json::from_value(encoded)
            .map_err(|source| RequestHeadersError::Encode { source })?;
    }
    let mut timeouts = RequestData::new();
    for field in ["timeout", "request_timeout", "stream_timeout"] {
        if let Some(value) = data.get(field) {
            let item = Json::deserialize(value)
                .map_err(|source| RequestHeadersError::Encode { source })?;
            timeouts.insert(field.to_owned(), item);
        }
    }
    let backend = backend_call_arguments(&forwarded, &timeouts, &principal, settings)?;
    merge(data, backend);
    Ok(())
}

fn merge(data: &mut Object, backend: BackendCallArguments) {
    if let Some(headers) = backend.headers {
        let fields = headers
            .into_iter()
            .map(|(name, value)| (name, JsonValue::from(value.expose())))
            .collect();
        data.insert("headers".to_owned(), JsonValue::Object(fields));
    }
    if let Some(organization) = backend.organization {
        data.insert("organization".to_owned(), JsonValue::String(organization));
    }
    for (name, value) in [
        ("timeout", backend.timeout),
        ("stream_timeout", backend.stream_timeout),
        ("keepalive_seconds", backend.keepalive_seconds),
    ] {
        if let Some(seconds) = value {
            data.insert(name.to_owned(), JsonValue::from(seconds));
        }
    }
    data.remove("client_side_timeout");
    if backend.client_side_timeout {
        data.insert("client_side_timeout".to_owned(), JsonValue::Bool(true));
    }
    if let Some(retries) = backend.num_retries {
        data.insert("num_retries".to_owned(), JsonValue::from(retries));
    }
}
