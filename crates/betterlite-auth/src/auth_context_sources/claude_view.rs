mod tests;

use std::collections::BTreeMap;

use betterlite_context::claude_code_client::is_claude_code_user_agent;

use super::claude::{
    CLAUDE_ROUTER_PREFIX, ONE_MILLION_SUFFIX, RoutingNames, claude_code_requested_group,
};

const ONE_MILLION_TOKENS: f64 = 1_000_000.0;
const GATEWAY_CLIENT_HEADER: &str = "x-gateway-client";
const CLAUDE_CODE_CLIENT: &str = "claude-code";

#[must_use]
pub fn claude_code_model_id(
    model_id: &str,
    max_input_tokens: Option<f64>,
    routing_names: &dyn RoutingNames,
) -> String {
    if model_id.contains('*') {
        return model_id.to_owned();
    }
    let lowercase = model_id.to_lowercase();
    let shaped = if lowercase.contains("claude") || lowercase.contains("anthropic") {
        model_id.to_owned()
    } else {
        format!("{CLAUDE_ROUTER_PREFIX}{}", hex::encode(model_id.as_bytes()))
    };
    let marked = if max_input_tokens.is_some_and(|tokens| tokens >= ONE_MILLION_TOKENS)
        && !shaped.to_lowercase().ends_with(ONE_MILLION_SUFFIX)
    {
        format!("{shaped}{ONE_MILLION_SUFFIX}")
    } else {
        shaped.clone()
    };
    [marked, shaped]
        .into_iter()
        .find(|candidate| {
            candidate.as_str() == model_id
                || claude_code_requested_group(candidate, routing_names).as_deref()
                    == Some(model_id)
        })
        .unwrap_or_else(|| model_id.to_owned())
}

#[must_use]
pub fn is_claude_code_client(headers: &BTreeMap<String, String>) -> bool {
    headers
        .get("user-agent")
        .is_some_and(|agent| is_claude_code_user_agent(agent))
        || headers
            .get(GATEWAY_CLIENT_HEADER)
            .is_some_and(|client| client.eq_ignore_ascii_case(CLAUDE_CODE_CLIENT))
}

#[must_use]
pub fn claude_code_view_ids(
    rows: &[(String, Option<f64>)],
    headers: &BTreeMap<String, String>,
    routing_names: &dyn RoutingNames,
) -> BTreeMap<String, String> {
    if !is_claude_code_client(headers) {
        return BTreeMap::new();
    }
    rows.iter()
        .map(|(model_id, max_input_tokens)| {
            (
                model_id.clone(),
                claude_code_model_id(model_id, *max_input_tokens, routing_names),
            )
        })
        .collect()
}
