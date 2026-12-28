use std::error::Error;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_a2a::agent_card::ProtocolVersion;
use betterlite_a2a::version_convert::{
    JsonObject, normalize_agent_card, normalize_jsonrpc_response, normalize_request_params,
};
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::provider::a2a::LiteLLMSendMessageResponse;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::forward::forward_jsonrpc;
use betterlite_proxy::agent_endpoints::a2a_forwarding::validate_push_url;

use super::card::{agent_proxy_url, point_first_interface};
use super::error::{Halt, InvokeError};
use super::prepare::{Prepared, no_url};
use super::request::RpcCall;
use super::{A2aRouteState, A2aServices, AuthFailure, Invocation};

pub const PUSH_CONFIG_SET: &str = "tasks/pushNotificationConfig/set";
pub const EXTENDED_CARD: &str = "agent/getAuthenticatedExtendedCard";
const PUSH_CONFIG_KEY: &str = "pushNotificationConfig";

// tasks/get, tasks/list, tasks/cancel, the push notification configs and the extended card go to the agent as JSON-RPC
pub async fn forward_task<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
    rpc: RpcCall,
    prepared: &Prepared,
) -> Result<Response, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let Some(agent_url) = prepared.agent_url.as_deref() else {
        return Ok(no_url(call));
    };
    let method = rpc.method.as_str();
    let params = converted_params(rpc.params, prepared.served, method);
    if method == PUSH_CONFIG_SET {
        check_push_config::<AuthFailure<P>>(&state.push_urls, &params).await?;
    }
    let body = forward_body(call, method, params);
    let headers = prepared.forwarding.as_deref();
    let forwarded = forward_jsonrpc(&state.client, agent_url, &body, headers).await;
    let mut result = forwarded.map_err(InvokeError::<AuthFailure<P>>::Forwarding)?;
    if method == EXTENDED_CARD {
        let proxy_url = agent_proxy_url(&state.custom_urls, &call.parts, &call.agent_id);
        rewrite_extended_card(&mut result, &proxy_url, prepared.served);
    } else {
        result = normalize_jsonrpc_response(result, prepared.served, method);
    }
    let answer = AgentJson::Object(result.into_iter().collect());
    let response = LiteLLMSendMessageResponse::from_a2a_response(&answer, Some(&call.body_id))
        .map_err(InvokeError::<AuthFailure<P>>::Response)?;
    let hooked = Box::pin(hook_success(state, call, &response)).await?;
    Ok(Json(dumped(hooked)).into_response())
}

// post_call_success_hook gets the response as its JSON and may hand back a changed one
pub async fn hook_success<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
    response: &LiteLLMSendMessageResponse,
) -> Result<AgentJson, InvokeError<AuthFailure<P>>>
where
    P: A2aServices,
{
    let encoded = serde_json::to_value(response).map_err(InvokeError::<AuthFailure<P>>::Data)?;
    let hooked = state
        .success
        .post_call_success(&call.key, &mut call.data, encoded);
    hooked.await.map_err(InvokeError::Port)
}

// model_dump(exclude_none=True) of the response the hooks gave back; anything but an object dumps as {}
#[must_use]
pub fn dumped(response: AgentJson) -> JsonObject {
    match response {
        AgentJson::Object(fields) => fields
            .into_iter()
            .filter(|(_name, value)| !value.is_null())
            .collect(),
        AgentJson::Null
        | AgentJson::Bool(_)
        | AgentJson::Number(_)
        | AgentJson::String(_)
        | AgentJson::Array(_) => JsonObject::new(),
    }
}

// object params are converted to what the agent expects at the served version; anything else goes as it came
#[must_use]
pub fn converted_params(params: AgentJson, served: ProtocolVersion, method: &str) -> AgentJson {
    match params {
        AgentJson::Object(fields) => {
            let converted = normalize_request_params(fields.into_iter().collect(), served, method);
            AgentJson::Object(converted.into_iter().collect())
        }
        unchanged @ (AgentJson::Null
        | AgentJson::Bool(_)
        | AgentJson::Number(_)
        | AgentJson::String(_)
        | AgentJson::Array(_)) => unchanged,
    }
}

#[must_use]
pub fn forward_body(call: &Invocation, method: &str, params: AgentJson) -> AgentJson {
    let body: JsonMap = [
        ("jsonrpc", AgentJson::String("2.0".to_owned())),
        ("id", call.body_id.clone()),
        ("method", AgentJson::String(method.to_owned())),
        ("params", params),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();
    AgentJson::Object(body)
}

// both the 0.3 url and the 1.0 first interface point at the proxy, so no client sees the agent's own address
fn rewrite_extended_card(result: &mut JsonObject, proxy_url: &str, served: ProtocolVersion) {
    let Some(AgentJson::Object(stored)) = result.get("result") else {
        return;
    };
    let mut card: JsonObject = stored.clone().into_iter().collect();
    if card.contains_key("url") {
        card.insert("url".to_owned(), AgentJson::String(proxy_url.to_owned()));
    }
    point_first_interface(&mut card, proxy_url);
    let normalized = normalize_agent_card(card, served);
    result.insert(
        "result".to_owned(),
        AgentJson::Object(normalized.into_iter().collect()),
    );
}

// a push callback the proxy would call later must be an https URL that passes the SSRF check
async fn check_push_config<Auth>(
    validator: &UrlValidator<SystemResolver>,
    params: &AgentJson,
) -> Result<(), InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    let AgentJson::Object(fields) = params else {
        return Err(InvokeError::Http {
            status: 400,
            detail: "params must be an object".to_owned(),
        });
    };
    let config = match fields.get(PUSH_CONFIG_KEY) {
        None => None,
        Some(AgentJson::Object(config)) => Some(config),
        Some(_not_object) => {
            return Err(InvokeError::Http {
                status: 400,
                detail: "pushNotificationConfig must be an object".to_owned(),
            });
        }
    };
    let callbacks = [
        fields.get("url"),
        config.and_then(|section| section.get("url")),
    ];
    for callback in callbacks.into_iter().flatten() {
        if !is_truthy(Some(callback)) {
            continue;
        }
        let AgentJson::String(url) = callback else {
            return Err(InvokeError::Http {
                status: 400,
                detail: "Push notification URL must be a string".to_owned(),
            });
        };
        validate_push_url(validator, url)
            .await
            .map_err(InvokeError::<Auth>::Forwarding)?;
    }
    Ok(())
}
