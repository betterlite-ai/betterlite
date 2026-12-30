use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{PassthroughCallArgs, PassthroughClient};
use betterlite_core::dispatch::llm_passthrough::route::{PassthroughRouteInput, RouteFlag};
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use crate::messages_call::plan::team_id_from_data;

// llm_passthrough_endpoints.py's pooled GigaChat client
const GIGACHAT_CLIENT: PassthroughClient = PassthroughClient {
    timeout: Duration::from_secs(600),
    connect_timeout: Duration::from_secs(5),
};

const MODEL: &str = "model";

const NAMED: [&str; 13] = [
    "method",
    "endpoint",
    MODEL,
    "custom_llm_provider",
    "api_base",
    "api_key",
    "request_query_params",
    "request_headers",
    "content",
    "data",
    "json",
    "params",
    "cookies",
];

// The named parameters of litellm.allm_passthrough_route as the request data carries them
#[derive(Deserialize)]
struct NamedArgs {
    method: String,
    endpoint: String,
    model: String,
    custom_llm_provider: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    request_query_params: Option<IndexMap<String, String>>,
    request_headers: Option<IndexMap<String, String>>,
    content: Option<String>,
    data: Option<JsonMap>,
    json: Option<JsonValue>,
    params: Option<IndexMap<String, String>>,
    cookies: Option<IndexMap<String, String>>,
}

// allm_passthrough_route(**data): the named keys to their fields and every other key to the kwargs
pub fn passthrough_args(
    data: &JsonMap,
    model: Option<&str>,
) -> Result<PassthroughCallArgs, serde_json::Error> {
    let mut extra = data.clone();
    let mut named = JsonMap::new();
    for key in NAMED {
        if let Some(value) = extra.remove(key) {
            named.insert(key.to_owned(), value);
        }
    }
    // the call's separate model stands in when the data carries none
    if let Some(separate) = model {
        named
            .entry(MODEL)
            .or_insert_with(|| JsonValue::from(separate));
    }
    let read: NamedArgs = serde_json::from_value(JsonValue::Object(named))?;
    // B3627 leaves the GigaChat client to the pipeline, and a client the request already carries wins
    let gigachat = read.custom_llm_provider.as_deref() == Some("gigachat");
    let client = (gigachat && !extra.contains_key("client")).then_some(GIGACHAT_CLIENT);
    Ok(PassthroughCallArgs {
        method: read.method,
        endpoint: read.endpoint,
        model: read.model,
        custom_llm_provider: read.custom_llm_provider,
        api_base: read.api_base,
        api_key: read.api_key,
        request_query_params: read.request_query_params,
        request_headers: read
            .request_headers
            .map(|pairs| pairs.into_iter().collect()),
        content: read.content.map(Bytes::from),
        data: read.data,
        // an upload list has no JSON form, so a files key stays in the kwargs
        files: None,
        json: read.json,
        params: read.params.map(|pairs| pairs.into_iter().collect()),
        cookies: read.cookies.map(|pairs| pairs.into_iter().collect()),
        client,
        extra,
    })
}

// The request facts route_llm_request branches on
#[must_use]
pub fn route_input(data: &JsonMap, key: &UserAPIKeyAuth) -> PassthroughRouteInput {
    let team_id = team_id_from_data(data);
    let model = data.get(MODEL).and_then(JsonValue::as_str);
    PassthroughRouteInput {
        model: model.unwrap_or_default().to_owned(),
        is_proxy_admin_without_team: RouteFlag(team_id.is_none() && auth_is_proxy_admin(key)),
        team_id,
        has_api_key_or_base: RouteFlag(
            data.contains_key("api_key") || data.contains_key("api_base"),
        ),
        has_user_config: RouteFlag(data.contains_key("user_config")),
        router_settings_override: data
            .get("router_settings_override")
            .and_then(JsonValue::as_object)
            .cloned(),
        user_model: None,
    }
}
