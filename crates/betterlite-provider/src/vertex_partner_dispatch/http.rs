use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::model_policy::error::VertexAiError;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::SecretString;
use serde_json::Value;
use uuid::Uuid;

use super::HandlerCall;

pub(super) async fn send_raw(
    client: &ProxiedClient,
    url: &str,
    body: Value,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> Result<betterlite_http::proxy::UpstreamResponse, VertexAiError> {
    let url = url::Url::parse(url).map_err(internal_error)?;
    let body = serde_json::to_vec(&body).map_err(internal_error)?;
    let mut header_map = HeaderMap::new();
    header_map.insert(
        HeaderName::from_static("authorization"),
        HeaderValue::try_from(format!(
            "Bearer {}",
            secrecy::ExposeSecret::expose_secret(token)
        ))
        .map_err(internal_error)?,
    );
    for (name, value) in headers {
        header_map.insert(
            HeaderName::try_from(name.as_str()).map_err(internal_error)?,
            HeaderValue::try_from(value.as_str()).map_err(internal_error)?,
        );
    }
    let response = client
        .send_following(OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers: header_map,
            body: RequestBody::Json(body),
            deadline: timeout.unwrap_or(client.limits.read_timeout),
        })
        .await
        .map_err(internal_error)?
        .buffered(client.limits.body_bytes)
        .await
        .map_err(internal_error)?;
    Ok(response)
}

pub(super) async fn llama3_response(
    client: &ProxiedClient,
    call: &HandlerCall,
    options: &Object,
) -> Result<VertexPartnerResult, VertexAiError> {
    let messages_value = serde_json::to_value(&call.messages).map_err(internal_error)?;
    let mut body = Object::from_iter([
        (String::from("model"), Value::String(call.model.clone())),
        (String::from("messages"), messages_value.clone()),
    ]);
    body.extend(
        options
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    let response = send_raw(
        client,
        &call.url,
        Value::Object(body.clone()),
        &call.access_token,
        &call.headers,
        call.timeout,
    )
    .await?;
    let mut logging = super::logging::PartnerLogging::new(&call.model)?;
    let env = logging.environment()?;
    let messages: Vec<Json> = serde_json::from_value(messages_value).map_err(internal_error)?;
    let request_data: indexmap::IndexMap<String, Json> =
        serde_json::from_value(Value::Object(body)).map_err(internal_error)?;
    let optional_params: indexmap::IndexMap<String, Json> =
        serde_json::from_value(Value::Object(options.clone())).map_err(internal_error)?;
    let litellm_params = indexmap::IndexMap::new();
    let reply = betterlite_vertex::partner_response_config::llama::llama3_transform_response::<
        std::convert::Infallible,
    >(
        betterlite_vertex::partner_response_config::PartnerResponseInput {
            model: &call.model,
            starting_id: "vertex-partner",
            status: response.status,
            headers: &response.headers,
            body: &response.body,
            messages: &messages,
            request_data: &request_data,
            optional_params: &optional_params,
            litellm_params: &litellm_params,
            json_mode: None,
            now: betterlite_openai::compatible_wire::system_clock(),
            identifier: Uuid::new_v4,
            disable_add_prefix_to_prompt: false,
            state: &mut logging.state,
            env: &env,
        },
    )
    .map_err(|error| VertexAiError {
        status_code: error.status_code().unwrap_or(500),
        message: error.to_string(),
        headers: None,
    })?;
    let reply = serde_json::from_value(serde_json::to_value(reply).map_err(internal_error)?)
        .map_err(internal_error)?;
    Ok(VertexPartnerResult::Chat(Box::new(reply)))
}

pub(super) fn internal_error<Failure>(error: Failure) -> VertexAiError
where
    Failure: fmt::Display,
{
    VertexAiError {
        status_code: 500,
        message: error.to_string(),
        headers: None,
    }
}
