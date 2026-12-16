use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::resolved_key::credential::safe_hash_api_key;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use secrecy::SecretString;

use super::super::fields::SessionPrincipal;
use super::support::{BUDGET_AGENT, auth_fields, environment};
use super::{
    agent_hooks, assert_budget_rejected, assert_memory_text, charge, keyed_routing_key, model_of,
    pre_call_passes, route_session, routing_key, session_request,
};
use crate::guardrails::callback_caps::traits::ProxyCallback;

fn opaque_naive_auth() -> UserAPIKeyAuth {
    let mut auth = auth_fields(&[
        ("api_key", "sk-test"),
        ("user_id", "user-1"),
        ("team_id", "team-1"),
        ("org_id", "org-1"),
        ("agent_id", "agent-1"),
        ("budget_reset_at", "2026-06-01T12:00:00"),
    ]);
    {
        let identity = request_identity(&mut auth);
        let _previous_span = identity.parent_span.replace(ParentOtelSpan::Opaque);
    }
    auth
}

#[tokio::test]
async fn session_hooks_accept_opaque_span_and_naive_budget_reset() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = opaque_naive_auth();
    let budget: &dyn ProxyCallback = hooks.session_budget.as_ref();
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let mut routed = session_request("session-1");
    pre_call_passes(routing, &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("routed-model"));
    let mut allowed = session_request("session-1");
    pre_call_passes(budget, &auth, &mut allowed).await;
    charge(&hooks, "1.25", "session-1", "agent-1").await;
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.2500, max_budget_per_session: $1.00.",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_presented_credential_stays_out_of_debug_and_cache_keys() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let presented = "sk-presented-secret-credential";
    let secret = SecretString::from(presented.to_owned());
    let auth = constructed_identity(Some(&secret), None, None).expect("the constructed auth");
    let principal = SessionPrincipal::from(&auth);
    let digest = safe_hash_api_key(presented);
    assert_eq!(principal.hashed_api_key, Some(digest.as_str()));
    let debug = format!("{principal:?}");
    assert!(!debug.contains(presented));
    assert!(!debug.contains("sk-"));
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let key = keyed_routing_key(presented, "session-1");
    assert_memory_text(&cache, &key, "routed-model").await;
    let mut routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("routed-model"));
    let keys = cache.in_memory_cache.ttl_entries().expect("the local keys");
    assert!(
        keys.iter()
            .any(|(stored, _)| stored.as_str() == key.as_str())
    );
    assert!(keys.iter().all(|(stored, _)| !stored.contains(presented)));
}

#[tokio::test]
async fn session_hooks_keyless_users_with_same_token_keep_separate_routes() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let token = "shared-token";
    let first = auth_fields(&[("token", token), ("user_id", "user-1")]);
    let second = auth_fields(&[("token", token), ("user_id", "user-2")]);
    route_session(&hooks, "session-1", "first-model", Some(&first)).await;
    let mut second_before = session_request("session-1");
    pre_call_passes(
        hooks.sensitive_routing.as_ref(),
        &second,
        &mut second_before,
    )
    .await;
    assert_eq!(model_of(&second_before), Some("gpt-4o"));
    route_session(&hooks, "session-1", "second-model", Some(&second)).await;
    let mut first_routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &first, &mut first_routed).await;
    assert_eq!(model_of(&first_routed), Some("first-model"));
    let mut second_routed = session_request("session-1");
    pre_call_passes(
        hooks.sensitive_routing.as_ref(),
        &second,
        &mut second_routed,
    )
    .await;
    assert_eq!(model_of(&second_routed), Some("second-model"));
    let first_key = routing_key("user:user-1", "session-1");
    let second_key = routing_key("user:user-2", "session-1");
    assert_memory_text(&cache, first_key.as_str(), "first-model").await;
    assert_memory_text(&cache, second_key.as_str(), "second-model").await;
    let keys = cache.in_memory_cache.ttl_entries().expect("the local keys");
    assert!(
        keys.iter()
            .any(|(stored, _)| stored.as_str() == first_key.as_str())
    );
    assert!(
        keys.iter()
            .any(|(stored, _)| stored.as_str() == second_key.as_str())
    );
    assert!(keys.iter().all(|(stored, _)| !stored.contains(token)));
}
