use super::logging::PartnerLogging;
use crate::prepared::body::headers::validated_wire_headers;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_openai::request::HeaderEntries;
use betterlite_vertex::partner_response_config::PartnerResponseInput;
use betterlite_vertex::partner_response_config::error::PartnerResponseError;
use betterlite_vertex::partner_response_config::llama::llama3_transform_response;
use indexmap::IndexMap;
use std::convert::Infallible;
use std::fmt;
use url::Url;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::containers::container_file_http::proxied::reply_headers;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::model_policy::error::VertexAiError;
use http::Method;
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::{HandlerCall, VertexPartnerResult};

impl HandlerCall {
    pub(super) fn wire_headers(&self) -> HeaderEntries {
        use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
        let mut entries = TextHeaders::wire_values(&self.text_headers);
        entries.extend(self.headers.clone());
        entries
    }
}

pub(super) async fn send_raw(
    client: &ProxiedClient,
    call: &HandlerCall,
    body: &Object,
) -> Result<UpstreamResponse, VertexAiError> {
    let url = Url::parse(&call.url).map_err(internal_error)?;
    let encoded = serde_json::to_vec(body).map_err(internal_error)?;
    let order = call.litellm_params.get("header_order");
    let names: Vec<String> = order.map(convert).transpose()?.unwrap_or_default();
    let mut ordered = HeaderEntries::new();
    let mut remaining = call.wire_headers();
    for name in names {
        if let Some(value) = remaining.shift_remove(&name) {
            ordered.insert(name, value);
        }
    }
    ordered.extend(remaining);
    let header_map =
        validated_wire_headers(&call.access_token, &ordered).map_err(internal_error)?;
    drop(ordered);
    let response = client
        .send_following(OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers: header_map,
            body: RequestBody::Json(encoded),
            deadline: call.timeout.unwrap_or(client.limits.read_timeout),
        })
        .await
        .map_err(internal_error)?
        .buffered(client.limits.body_bytes)
        .await
        .map_err(internal_error)?;
    check_status(&response)?;
    Ok(response)
}

pub(super) async fn llama3_response(
    client: &ProxiedClient,
    call: &HandlerCall,
    options: &Object,
) -> Result<VertexPartnerResult, VertexAiError> {
    let body = chat_body(call, options)?;
    let response = send_raw(client, call, &body).await?;
    let mut logging = PartnerLogging::new(&call.model)?;
    let env = logging.resources.environment();
    let messages: Vec<Json> = convert(&call.messages)?;
    let request_data: IndexMap<String, Json> = convert(&body)?;
    let optional_params: IndexMap<String, Json> = convert(options)?;
    let litellm_params = convert(&call.litellm_params)?;
    let reply = llama3_transform_response::<Infallible>(PartnerResponseInput {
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
        now: system_clock(),
        identifier: Uuid::new_v4,
        disable_add_prefix_to_prompt: false,
        state: &mut logging.state,
        env: &env,
    })
    .map_err(|error| match error {
        PartnerResponseError::Llama(vertex) => vertex,
        other @ (PartnerResponseError::Claude(_)
        | PartnerResponseError::Ai21(_)
        | PartnerResponseError::Json(_)) => internal_error(other),
    })?;
    let converted = convert(&reply)?;
    Ok(VertexPartnerResult::Chat(Box::new(converted)))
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

pub(super) fn convert<Source, Target>(source: &Source) -> Result<Target, VertexAiError>
where
    Source: Serialize + ?Sized,
    Target: DeserializeOwned,
{
    serde_json::to_string(source)
        .and_then(|encoded| serde_json::from_str(&encoded))
        .map_err(internal_error)
}

fn chat_body(call: &HandlerCall, options: &Object) -> Result<Object, VertexAiError> {
    let messages_value = serde_json::to_value(&call.messages).map_err(internal_error)?;
    let mut body = Object::from_iter([
        (String::from("model"), serde_json::json!(call.model)),
        (String::from("messages"), messages_value),
    ]);
    body.extend(
        options
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    Ok(body)
}

fn check_status(response: &UpstreamResponse) -> Result<(), VertexAiError> {
    if !(200..300).contains(&response.status) {
        return Err(VertexAiError {
            status_code: response.status,
            message: decode_replacing_invalid(&response.body),
            headers: Some(reply_headers(&response.headers)),
        });
    }
    Ok(())
}
