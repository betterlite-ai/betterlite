use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::model_policy::error::VertexAiError;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::SecretString;
use serde_json::Value;
use uuid::Uuid;

use super::{HandlerCall, VertexPartnerResult};

pub(super) fn decode_reply(
    response: betterlite_http::proxy::UpstreamResponse,
) -> Result<VertexPartnerResult, VertexAiError> {
    if !(200..300).contains(&response.status) {
        let headers = response
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), value.to_owned()))
            })
            .collect();
        return Err(VertexAiError {
            status_code: response.status,
            message: String::from_utf8_lossy(&response.body).into_owned(),
            headers: Some(headers),
        });
    }
    let reply = serde_json::from_slice(&response.body).map_err(internal_error)?;
    Ok(VertexPartnerResult::Chat(Box::new(reply)))
}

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
) -> Result<VertexPartnerResult, VertexAiError> {
    let messages_value = serde_json::to_value(&call.messages).map_err(internal_error)?;
    let mut body = Object::from_iter([
        (String::from("model"), Value::String(call.model.clone())),
        (String::from("messages"), messages_value.clone()),
    ]);
    body.extend(
        call.optional_params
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
        serde_json::from_value(Value::Object(call.optional_params.clone()))
            .map_err(internal_error)?;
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
