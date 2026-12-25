use std::collections::BTreeMap;

use axum::http::HeaderMap;
use betterlite_auth::agent_caller::caller_auth::agent_caller_auth;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::api::agents::merge_agent_headers;
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::{
    CallerIdentity, HeaderPairs, caller_identity_headers,
};
use indexmap::IndexMap;

// dict(request.headers) with lowercased names: a repeated header keeps its last value; Starlette's latin-1 has no UTF-8 twin, so such a value is left out
#[must_use]
pub fn lowercase_headers(headers: &HeaderMap) -> IndexMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let text = value.to_str().ok()?;
            Some((name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

// the human behind the call: an agent key acting for an invoking user forwards that user, as B4788 caps a chain of agents
pub fn caller_identity(key: &UserAPIKeyAuth) -> Result<HeaderPairs, AgentCallerError> {
    let stand_in = agent_caller_auth(key)?;
    let source = stand_in.as_ref().unwrap_or(key);
    let identity = CallerIdentity {
        agent_caller: None,
        user_id: source.request_quota_view().user_id.map(str::to_owned),
        team_id: team_id(source).map(str::to_owned),
    };
    Ok(caller_identity_headers(&identity))
}

// the agent's extra_headers read off the request, then each x-a2a-<agent id or name>- header with its prefix cut, then the static headers
#[must_use]
pub fn agent_headers(
    agent: &AgentResponse,
    request: &IndexMap<String, String>,
) -> Option<BTreeMap<String, String>> {
    let mut dynamic = BTreeMap::new();
    for name in agent.extra_headers.iter().flatten() {
        if let Some(value) = request.get(&name.to_lowercase()) {
            dynamic.insert(name.clone(), value.clone());
        }
    }
    for alias in [&agent.agent_id, &agent.agent_name] {
        let prefix = format!("x-a2a-{}-", alias.to_lowercase());
        for (name, value) in request {
            let forwarded = name.strip_prefix(&prefix).filter(|rest| !rest.is_empty());
            if let Some(header) = forwarded {
                dynamic.insert(header.to_owned(), value.clone());
            }
        }
    }
    let static_headers = agent
        .static_headers
        .as_ref()
        .filter(|headers| !headers.is_empty());
    merge_agent_headers((!dynamic.is_empty()).then_some(&dynamic), static_headers)
}
