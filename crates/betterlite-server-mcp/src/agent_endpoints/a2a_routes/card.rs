use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error;

use axum::Json;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_a2a::version_convert::{JsonObject, normalize_agent_card};
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use serde_json::value::RawValue;

use super::error::InvokeError;
use super::headers::lowercase_headers;
use super::ports::AgentGate;
use super::served::served_version;
use super::{A2aRouteState, A2aServices};

const URL_KEY: &str = "url";
const INTERFACES_KEY: &str = "supportedInterfaces";
pub const CARD_FIELD: &str = "agent_card_params";

// get_agent_card: an HTTPException passes through, any other error is logged and answers 500 with its text
pub async fn agent_card<P>(
    state: &A2aRouteState<P>,
    agent_id: &str,
    key: &UserAPIKeyAuth,
    parts: &Parts,
) -> Response
where
    P: A2aServices,
{
    match proxied_card(state, agent_id, key, parts).await {
        Ok(card) => Json(card).into_response(),
        Err(error) => match error.into_http() {
            Ok(answer) => answer,
            Err(unexpected) => {
                tracing::error!("Error getting agent card: {unexpected}");
                let detail = AgentJson::String(unexpected.to_string());
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(DetailBody { detail }),
                )
                    .into_response()
            }
        },
    }
}

async fn proxied_card<P>(
    state: &A2aRouteState<P>,
    agent_id: &str,
    key: &UserAPIKeyAuth,
    parts: &Parts,
) -> Result<JsonObject, InvokeError<Infallible>>
where
    P: A2aServices,
{
    let Some(agent) = state.agents.agent(agent_id).await else {
        return Err(InvokeError::Http {
            status: 404,
            detail: format!("Agent '{agent_id}' not found"),
        });
    };
    check_access::<Infallible>(state.access.as_ref(), &agent, agent_id, key).await?;
    let mut card = stored_field::<Infallible>(&agent.agent_card_params, CARD_FIELD)?;
    if card.is_empty() {
        return Err(InvokeError::Http {
            status: 404,
            detail: format!("Agent '{agent_id}' has no agent card configured"),
        });
    }
    let proxy_url = agent_proxy_url(&state.custom_urls, parts, agent_id);
    let served = served_version(&card, None, &lowercase_headers(&parts.headers));
    card.insert(URL_KEY.to_owned(), AgentJson::String(proxy_url.clone()));
    point_first_interface(&mut card, &proxy_url);
    Ok(normalize_agent_card(card, served))
}

// AgentRequestHandler.is_agent_allowed: a refusal is an HTTP 403 with the id the caller named
pub async fn check_access<Auth>(
    access: &dyn AgentGate,
    agent: &AgentResponse,
    agent_id: &str,
    key: &UserAPIKeyAuth,
) -> Result<(), InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    match access.is_allowed(&agent.agent_id, key).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(InvokeError::Http {
            status: 403,
            detail: format!(
                "Agent '{agent_id}' is not allowed for your key/team. Contact proxy admin for access."
            ),
        }),
        Err(error) => Err(InvokeError::Access(error)),
    }
}

// the registry keeps the agent's JSON fields as they were stored, so each one parses here
pub fn stored_field<Auth>(
    stored: &BTreeMap<String, Box<RawValue>>,
    field: &'static str,
) -> Result<JsonObject, InvokeError<Auth>>
where
    Auth: Error + 'static,
{
    let parsed: Result<JsonObject, serde_json::Error> = stored
        .iter()
        .map(|(name, value)| {
            serde_json::from_str::<AgentJson>(value.get()).map(|decoded| (name.clone(), decoded))
        })
        .collect();
    parsed.map_err(|source| InvokeError::Stored { field, source })
}

// get_custom_url(str(request.base_url), route=f"a2a/{agent_id}")
#[must_use]
pub fn agent_proxy_url(urls: &CustomUrls, parts: &Parts, agent_id: &str) -> String {
    let root_path = get_request_root_path(&parts.extensions, "");
    let base_url = RequestHost::read(&parts.uri, &parts.headers).base_url(&root_path);
    urls.custom_route_url(&base_url, &root_path, &format!("a2a/{agent_id}"))
}

// the 1.0 card carries its URL in the first interface; a first entry that is no object has no url to set
pub fn point_first_interface(card: &mut JsonObject, proxy_url: &str) {
    if let Some(AgentJson::Array(interfaces)) = card.get_mut(INTERFACES_KEY)
        && let Some(AgentJson::Object(first)) = interfaces.first_mut()
    {
        first.insert(URL_KEY.to_owned(), AgentJson::String(proxy_url.to_owned()));
    }
}
