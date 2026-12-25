#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use crate::auth_context_sources::claude::RoutingNames;

use super::{claude_code_model_id, claude_code_view_ids, is_claude_code_client};

const GPT_4O_VIEW_ID: &str = "claude-router-6770742d346f";

struct RouteSet(BTreeSet<String>);

impl RoutingNames for RouteSet {
    fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }
}

fn routes(names: &[&str]) -> RouteSet {
    RouteSet(
        names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>(),
    )
}

#[test]
fn listing_names_claude_code_model_ids() {
    let names = routes(&[
        "claude-3-haiku",
        "gpt-4o",
        "openai/*",
        "anthropic/*",
        "anthropic/custom",
    ]);
    assert_eq!(
        claude_code_model_id("claude-3-haiku", None, &names),
        "claude-3-haiku"
    );
    assert_eq!(claude_code_model_id("gpt-4o", None, &names), GPT_4O_VIEW_ID);
    assert_eq!(
        claude_code_model_id("gpt-4o", Some(1_000_000.0_f64), &names),
        "claude-router-6770742d346f[1m]"
    );
    assert_eq!(
        claude_code_model_id("anthropic/custom", None, &names),
        "anthropic/custom"
    );
    assert_eq!(
        claude_code_model_id("openai/*", Some(1_000_000.0_f64), &names),
        "openai/*"
    );
    assert_eq!(
        claude_code_model_id("anthropic/*", Some(1_000_000.0_f64), &names),
        "anthropic/*"
    );
}

#[test]
fn listing_names_mark_one_million_only_from_threshold() {
    let names = routes(&["gpt-4o"]);
    assert_eq!(
        claude_code_model_id("gpt-4o", Some(999_999.0_f64), &names),
        "claude-router-6770742d346f"
    );
    assert_eq!(
        claude_code_model_id("gpt-4o", Some(1_000_000.0_f64), &names),
        "claude-router-6770742d346f[1m]"
    );
    assert_eq!(
        claude_code_model_id("gpt-4o", Some(1_000_001.0_f64), &names),
        "claude-router-6770742d346f[1m]"
    );
}

#[test]
fn listing_names_require_routing_name_for_compatibility_id() {
    let unrouted = routes(&[]);
    assert_eq!(claude_code_model_id("gpt-4o", None, &unrouted), "gpt-4o");
    let claimed_view = routes(&[GPT_4O_VIEW_ID]);
    assert_eq!(
        claude_code_model_id("gpt-4o", None, &claimed_view),
        "gpt-4o"
    );
    let marked_view = routes(&["claude-router-6770742d346f[1m]"]);
    assert_eq!(
        claude_code_model_id("gpt-4o", Some(1_000_000.0_f64), &marked_view),
        "gpt-4o"
    );
    let marked_route = routes(&["gpt-4o[1m]"]);
    assert_eq!(
        claude_code_model_id("gpt-4o", Some(1_000_000.0_f64), &marked_route),
        "gpt-4o"
    );
}

#[test]
fn listing_names_keep_case_insensitive_claude_and_anthropic_ids() {
    let names = routes(&[
        "Claude-3-Haiku",
        "ANTHROPIC/custom",
        "claude-3-haiku[1m]",
        "claude-3[1M]",
    ]);
    assert_eq!(
        claude_code_model_id("Claude-3-Haiku", None, &names),
        "Claude-3-Haiku"
    );
    assert_eq!(
        claude_code_model_id("ANTHROPIC/custom", Some(1_000_000.0_f64), &names),
        "ANTHROPIC/custom[1m]"
    );
    assert_eq!(
        claude_code_model_id("claude-3-haiku[1m]", Some(2_000_000.0_f64), &names),
        "claude-3-haiku[1m]"
    );
    assert_eq!(
        claude_code_model_id("claude-3[1M]", Some(2_000_000.0_f64), &names),
        "claude-3[1M]"
    );
}

#[test]
fn listing_names_select_claude_code_view_for_both_client_signals() {
    let user_agent = BTreeMap::from([("user-agent".to_owned(), "claude-code/2.0".to_owned())]);
    let gateway = BTreeMap::from([("x-gateway-client".to_owned(), "Claude-Code".to_owned())]);
    assert!(is_claude_code_client(&user_agent));
    assert!(is_claude_code_client(&gateway));
    let rows = vec![("gpt-4o".to_owned(), None)];
    let names = routes(&["gpt-4o"]);
    let view_ids = claude_code_view_ids(&rows, &user_agent, &names);
    assert_eq!(view_ids.len(), 1);
    assert_eq!(
        view_ids.get("gpt-4o").map(String::as_str),
        Some(GPT_4O_VIEW_ID)
    );
    let gateway_views = claude_code_view_ids(&rows, &gateway, &names);
    assert_eq!(
        gateway_views.get("gpt-4o").map(String::as_str),
        Some(GPT_4O_VIEW_ID)
    );
}

#[test]
fn listing_names_claude_code_view_empty_for_other_clients() {
    let headers = BTreeMap::from([
        ("user-agent".to_owned(), "Claude-Code/2.0".to_owned()),
        ("x-gateway-client".to_owned(), "other-router".to_owned()),
    ]);
    assert!(!is_claude_code_client(&headers));
    let rows = vec![("gpt-4o".to_owned(), Some(1_000_000.0_f64))];
    let names = routes(&["gpt-4o"]);
    assert!(claude_code_view_ids(&rows, &headers, &names).is_empty());
    let empty = BTreeMap::new();
    assert!(!is_claude_code_client(&empty));
}
