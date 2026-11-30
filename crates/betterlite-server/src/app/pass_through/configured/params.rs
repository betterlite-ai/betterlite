use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::header::{HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue};
use betterlite_auth::pass_through_registry::PassThroughMetadata;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::passthrough::route_registration::PassthroughParams;
use crate::passthrough_route_factory::PassThroughRouteParams;

// B3615's arguments, from the entry the registry returned and the winning route's shape
pub(super) fn route_params(
    metadata: PassThroughMetadata,
    params: PassthroughParams,
    include_subpath: bool,
) -> Result<PassThroughRouteParams, DispatchError> {
    Ok(PassThroughRouteParams {
        endpoint: metadata.path,
        target: params.target,
        custom_headers: header_map(params.custom_headers.as_ref())?,
        forward_headers: params.forward_headers,
        merge_query_params: params.merge_query_params,
        include_subpath: include_subpath.then_some(true),
        cost_per_request: params.cost_per_request,
        custom_llm_provider: None,
        is_streaming_request: None,
        query_params: None,
        default_query_params: query_parameters(params.default_query_params.as_ref())?,
        guardrails: params.guardrails.map(Json::Object),
        config_file_path: params.config_file_path,
        timeout: params.timeout,
    })
}

// the key the global auth stage put in the extensions, or LiteLLM's bare UserAPIKeyAuth()
pub(super) fn request_auth(request: &Request) -> Result<UserAPIKeyAuth, AuthError> {
    let source = request
        .extensions()
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.clone());
    default_management_auth(source.as_ref())
}

fn header_map(custom: Option<&JsonObject>) -> Result<HeaderMap, DispatchError> {
    let mut headers = HeaderMap::new();
    let Some(configured) = custom else {
        return Ok(headers);
    };
    for (name, value) in configured {
        let Json::Text(text) = value else {
            return Err(DispatchError::HeaderNotText(name.clone()));
        };
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            DispatchError::HeaderName {
                name: name.clone(),
                source,
            }
        })?;
        let header_value =
            HeaderValue::from_str(text).map_err(|source| DispatchError::HeaderValue {
                name: name.clone(),
                source,
            })?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

fn query_parameters(
    defaults: Option<&JsonObject>,
) -> Result<Option<QueryParameters>, DispatchError> {
    let Some(configured) = defaults else {
        return Ok(None);
    };
    let mut query = QueryParameters::new();
    for (name, value) in configured {
        query.insert(name.clone(), query_value(name, value)?);
    }
    Ok(Some(query))
}

fn query_value(name: &str, value: &Json) -> Result<QueryValue, DispatchError> {
    match value {
        Json::Text(text) => Ok(QueryValue::Single(text.clone())),
        Json::List(items) => {
            let mut texts = Vec::new();
            for item in items {
                let Json::Text(text) = item else {
                    return Err(DispatchError::QueryNotText(name.to_owned()));
                };
                texts.push(text.clone());
            }
            Ok(QueryValue::Multiple(texts))
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => {
            Err(DispatchError::QueryNotText(name.to_owned()))
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DispatchError {
    #[error("pass-through header {0} is not text")]
    HeaderNotText(String),
    #[error("pass-through header name {name} is invalid: {source}")]
    HeaderName {
        name: String,
        source: InvalidHeaderName,
    },
    #[error("pass-through header value for {name} is invalid: {source}")]
    HeaderValue {
        name: String,
        source: InvalidHeaderValue,
    },
    #[error("default query parameter {0} must be text or a list of text")]
    QueryNotText(String),
}
