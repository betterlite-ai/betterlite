#![cfg(test)]

use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_principal_metadata::principal::logged_api_key;
use betterlite_logging::fields::payload::records::StandardLoggingMetadata;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::super::events;
use super::support::{auth, decision, details, entries, hashed_key, success_call};

fn assert_identity_facts(facts: &PrincipalFacts, hash: &str) {
    assert_eq!(facts.api_key_hash.as_deref(), Some(hash));
    assert!(facts.is_session_token);
    assert_eq!(facts.key_alias.as_deref(), Some("alias-1"));
    assert_eq!(facts.spend, Decimal::ZERO);
    assert_eq!(facts.max_budget, Some(Decimal::new(125_i64, 1_u32)));
}

fn assert_principal_ids(facts: &PrincipalFacts) {
    assert_eq!(facts.team_id.as_deref(), Some("team-1"));
    assert_eq!(facts.team_alias.as_deref(), Some("team-alias"));
    assert_eq!(facts.project_id.as_deref(), Some("project-1"));
    assert_eq!(facts.org_id.as_deref(), Some("org-1"));
    assert_eq!(facts.user_id.as_deref(), Some("user-1"));
}

fn assert_absent_budget_facts(facts: &PrincipalFacts) {
    assert_eq!(facts.budget_reset_at, None);
    assert!(facts.user_spend.is_none());
    assert!(facts.user_max_budget.is_none());
    assert!(facts.team_spend.is_none());
    assert!(facts.team_max_budget.is_none());
}

fn assert_absent_profile_facts(facts: &PrincipalFacts) {
    assert!(facts.end_user_max_budget.is_none());
    assert!(facts.project_alias.is_none());
    assert!(facts.organization_alias.is_none());
    assert!(facts.user_email.is_none());
    assert!(facts.end_user_id.is_none());
}

fn assert_absent_agent_facts(facts: &PrincipalFacts) {
    assert!(facts.request_route.is_none());
    assert!(facts.agent_id.is_none());
    assert!(facts.invoked_agent_id.is_none());
    assert!(facts.managed_agent_context.is_none());
    assert!(facts.budget_reservation.is_none());
}

fn assert_absent_metadata_facts(facts: &PrincipalFacts) {
    assert!(facts.matched_model_access_groups.is_empty());
    assert!(facts.metadata.is_empty());
    assert!(facts.team_metadata.is_none());
    assert!(facts.project_metadata.is_none());
    assert!(facts.organization_metadata.is_none());
}

#[test]
fn legacy_principal_facts_read_auth_with_timezone_free_budget_reset() {
    let auth = auth(
        r#"{"api_key":"key-1","key_alias":"alias-1","is_session_token":true,"max_budget":12.5,"team_id":"team-1","team_alias":"team-alias","project_id":"project-1","org_id":"org-1","user_id":"user-1","budget_reset_at":"2024-01-01T00:00:00"}"#,
    );
    let hash = hashed_key(&auth);
    let facts = events::principal_facts(&auth);
    assert_identity_facts(&facts, hash.as_str());
    assert_principal_ids(&facts);
    assert_absent_budget_facts(&facts);
    assert_absent_profile_facts(&facts);
    assert_absent_agent_facts(&facts);
    assert_absent_metadata_facts(&facts);
}

#[test]
fn legacy_events_read_end_user_from_kwargs_user() {
    let text = success_call(details(r#"{"user":"end-1"}"#), Json::Null);
    assert_eq!(
        events::json_text(text.call_details.get("user")),
        Some("end-1")
    );
    let numeric = success_call(details(r#"{"user":7}"#), Json::Null);
    assert_eq!(events::json_text(numeric.call_details.get("user")), None);
    let null = success_call(details(r#"{"user":null}"#), Json::Null);
    assert_eq!(events::json_text(null.call_details.get("user")), None);
    let absent = success_call(IndexMap::new(), Json::Null);
    assert_eq!(events::json_text(absent.call_details.get("user")), None);
}

#[test]
fn legacy_events_parse_failure_metadata() {
    let payload: StandardLoggingMetadata =
        serde_json::from_str(r#"{"user_api_key_hash":"authenticated"}"#)
            .expect("the metadata fixture parses");
    let identified = entries(&[
        ("user_api_key", decision(r#""spoofed""#)),
        ("global_max_parallel_requests", decision("5")),
    ]);
    assert_eq!(
        events::failure_metadata(&payload, &identified),
        (Some("authenticated"), Some(5_i64))
    );
    let nulls = entries(&[
        ("user_api_key", decision(r#""hashed""#)),
        ("global_max_parallel_requests", decision(r#""5""#)),
    ]);
    assert_eq!(
        events::failure_metadata(&payload, &nulls),
        (Some("authenticated"), None)
    );
    let hashless = StandardLoggingMetadata::default();
    let absent = entries(&[("user_api_key", decision(r#""hashed""#))]);
    assert_eq!(events::failure_metadata(&hashless, &absent), (None, None));
    assert_eq!(
        events::failure_metadata(&hashless, &entries(&[])),
        (None, None)
    );
    let whole = entries(&[("global_max_parallel_requests", decision("5.0"))]);
    assert_eq!(
        events::failure_metadata(&hashless, &whole),
        (None, Some(5_i64))
    );
    let fractional = entries(&[("global_max_parallel_requests", decision("5.5"))]);
    assert_eq!(
        events::failure_metadata(&hashless, &fractional),
        (None, None)
    );
}

#[test]
fn legacy_events_derive_authenticated_user_key() {
    let regular = auth(r#"{"api_key":"key-1"}"#);
    let regular_facts = events::principal_facts(&regular);
    assert_eq!(
        logged_api_key(&regular_facts).map(str::to_owned),
        Some(hashed_key(&regular))
    );
    let session = auth(
        r#"{"api_key":"key-1","key_alias":"alias-1","is_session_token":true,"max_budget":12.5,"team_id":"team-1","team_alias":"team-alias","project_id":"project-1","org_id":"org-1","user_id":"user-1","budget_reset_at":"2024-01-01T00:00:00"}"#,
    );
    let session_facts = events::principal_facts(&session);
    assert_eq!(
        logged_api_key(&session_facts).map(str::to_owned),
        Some(String::from("alias-1"))
    );
    let missing = auth("{}");
    let missing_facts = events::principal_facts(&missing);
    assert_eq!(logged_api_key(&missing_facts), None);
}
