pub mod error;
pub mod ports;

mod tests;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_core::agents::json::AgentJson;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};

use self::error::RoutingError;
use self::ports::{AgentLookup, CompletionBridge, InvocationGate};

const A2A_PREFIX: &str = "a2a/";
const API_BASE: &str = "api_base";

// is_proxy_admin is the proxy admin role only; every other role goes through the gate
pub struct RoutingAuth<Key> {
    pub is_proxy_admin: bool,
    pub key: Key,
}

pub struct A2aModelRequest<Key> {
    pub model: AgentJson,
    pub route_type: String,
    pub data: JsonObject,
    pub auth: Option<RoutingAuth<Key>>,
}

// route_request's branch for an "a2a/<agent>" model; None lets the caller's own routing go on
pub async fn route_a2a_model<L, G, B>(
    lookup: &L,
    gate: &G,
    bridge: &B,
    request: A2aModelRequest<G::Key>,
) -> Result<Option<B::Output>, RoutingError<L::Failure>>
where
    L: AgentLookup,
    G: InvocationGate,
    B: CompletionBridge,
{
    let A2aModelRequest {
        model,
        route_type,
        mut data,
        auth,
    } = request;
    let Some(model_name) = model.as_str() else {
        return Ok(None);
    };
    let Some(agent_name) = model_name.strip_prefix(A2A_PREFIX) else {
        return Ok(None);
    };
    let route = route_endpoint(&route_type).unwrap_or(&route_type);
    // an agent is no router model, so the model read-through has nothing to retry
    let missing = ProxyModelNotFoundError::new(route, model_name, false);
    let api_base = agent_base(lookup, gate, auth.as_ref(), agent_name, missing).await?;
    tracing::debug!("[A2A] Routing {model_name} to {api_base}");
    data.insert(API_BASE.to_owned(), AgentJson::String(api_base));
    Ok(Some(bridge.call(&route_type, data).await))
}

// a proxy admin skips the gate unless the agent's identity is managed, and a call with no key never counts as admin
async fn agent_base<L, G>(
    lookup: &L,
    gate: &G,
    auth: Option<&RoutingAuth<G::Key>>,
    agent_name: &str,
    missing: ProxyModelNotFoundError,
) -> Result<String, RoutingError<L::Failure>>
where
    L: AgentLookup,
    G: InvocationGate,
{
    let found = lookup
        .get(agent_name)
        .await
        .map_err(|source| RoutingError::Lookup { source })?;
    let Some(agent) = found else {
        tracing::error!("[A2A] Agent '{agent_name}' not found in registry");
        return Err(RoutingError::from(missing));
    };
    let is_admin = auth.is_some_and(|caller| caller.is_proxy_admin);
    if (!is_admin || agent.identity_managed) && !gate.is_allowed(&agent.agent_id, auth).await {
        return Err(RoutingError::Forbidden {
            agent_name: agent_name.to_owned(),
        });
    }
    agent.agent_card_params.url.ok_or_else(|| {
        tracing::error!("[A2A] Agent '{agent_name}' has no URL configured");
        RoutingError::from(missing)
    })
}
