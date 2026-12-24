use std::collections::BTreeSet;

use betterlite_core::agents::AgentCaller;
use indexmap::IndexMap;

pub const USER_ID_HEADER: &str = "X-LiteLLM-User-Id";
pub const TEAM_ID_HEADER: &str = "X-LiteLLM-Team-Id";
pub const TRACE_ID_HEADER: &str = "X-LiteLLM-Trace-Id";
const RESERVED_PREFIX: &str = "x-litellm-";

pub type HeaderPairs = Vec<(String, String)>;

// the caller fills this from the key, since the key's own fields are private to betterlite-auth
pub struct CallerIdentity {
    pub agent_caller: Option<AgentCaller>,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
}

pub struct ForwardingInput {
    pub caller_identity: HeaderPairs,
    pub trace_id: Option<String>,
    pub agent_extra_headers: Option<HeaderPairs>,
    pub backend_auth: Option<HeaderPairs>,
}

// an agent key acting for a user forwards that user, so a chain of agents stays capped at what the first caller may reach
#[must_use]
pub fn caller_identity_headers(caller: &CallerIdentity) -> HeaderPairs {
    let (user_id, team_id) = caller.agent_caller.as_ref().map_or(
        (caller.user_id.as_deref(), caller.team_id.as_deref()),
        |agent| (agent.user_id.as_deref(), agent.team_id.as_deref()),
    );
    [(USER_ID_HEADER, user_id), (TEAM_ID_HEADER, team_id)]
        .into_iter()
        .filter_map(|(name, value)| {
            value
                .filter(|text| !text.is_empty())
                .map(|text| (name.to_owned(), text.to_owned()))
        })
        .collect()
}

// a later source replaces an earlier value under the exact same name and keeps its place, as a Python dict does
#[must_use]
pub fn forwarding_headers(input: &ForwardingInput) -> Option<HeaderPairs> {
    let backend_auth = input.backend_auth.as_deref().unwrap_or_default();
    let minted: BTreeSet<String> = backend_auth
        .iter()
        .map(|(name, _value)| name.to_lowercase())
        .collect();
    let passthrough = input
        .agent_extra_headers
        .iter()
        .flatten()
        .filter(|(name, _value)| {
            let lowered = name.to_lowercase();
            !lowered.starts_with(RESERVED_PREFIX) && !minted.contains(&lowered)
        });
    let trace = input
        .trace_id
        .iter()
        .filter(|trace_id| !trace_id.is_empty())
        .map(|trace_id| (TRACE_ID_HEADER.to_owned(), trace_id.clone()));
    let merged: IndexMap<String, String> = passthrough
        .cloned()
        .chain(input.caller_identity.iter().cloned())
        .chain(trace)
        .chain(backend_auth.iter().cloned())
        .collect();
    (!merged.is_empty()).then(|| merged.into_iter().collect())
}
