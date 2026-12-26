use super::{host::PredictionHost, wire::CachePredictionRequest};
use crate::prompt_cache_routes::error::RouteError;
use axum::body::Bytes;
use betterlite_anthropic::cache_aware_routing::AnthropicCacheRouting;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    request_body::ParsedBody,
    request_destination::RequestData,
    request_principal_metadata::tags::{apply_header_tags, apply_key_tags},
};
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

pub(crate) struct Prepared {
    pub input: CachePredictionRequest,
    pub headers: HeaderMap,
    pub cached: Option<ParsedBody>,
    pub bytes: Bytes,
}

#[derive(Deserialize)]
pub(crate) struct CallerFacts {
    pub api_key: Option<SecretString>,
    pub team_id: Option<String>,
    pub config: Option<JsonObject>,
    pub metadata: JsonObject,
}

pub(crate) struct Comparison<'request, H: PredictionHost> {
    pub host: &'request H,
    pub caller: &'request UserAPIKeyAuth,
    pub identity: &'request str,
    pub routing: &'request AnthropicCacheRouting,
    pub data: &'request RequestData,
}

pub(crate) fn capacity_data(
    prepared: &Prepared,
    facts: &CallerFacts,
) -> Result<RequestData, RouteError> {
    let mut data = match &prepared.cached {
        Some(cached) => serde_json::from_slice(&serde_json::to_vec(&cached.visible())?)?,
        None => serde_json::from_slice(&prepared.bytes)?,
    };
    let headers: IndexMap<String, String> = prepared
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect();
    apply_header_tags(&mut data, &headers, ApiLimits::default());
    apply_key_tags(&mut data, &facts.metadata, ApiLimits::default());
    Ok(data)
}
