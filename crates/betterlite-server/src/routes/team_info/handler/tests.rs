#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::team_access::access::OrgRoles as _;
use betterlite_server_management::team_info::error::TeamInfoError;
use betterlite_server_management::team_info::response::MemberBudgetSource;

use super::{NoOrgRoles, SpendBudgetPolicy, error_response, status_from_code};

fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the metadata value is JSON")
}

#[tokio::test]
async fn no_org_roles_denies_org_admin() {
    let allowed = NoOrgRoles
        .is_org_admin("user-1", "org-1")
        .await
        .expect("the fallback lookup cannot fail");
    assert!(!allowed);
}

#[test]
fn budget_policy_reads_default_budget_id() {
    let policy = SpendBudgetPolicy;
    let found = BTreeMap::from([(String::from("team_member_budget_id"), json("\"b1\""))]);
    assert_eq!(policy.default_budget_id(Some(&found)), Some("b1"));
    let null = BTreeMap::from([(String::from("team_member_budget_id"), json("null"))]);
    assert_eq!(policy.default_budget_id(Some(&null)), None);
    assert_eq!(policy.default_budget_id(None), None);
}

#[test]
fn budget_policy_maps_member_budget_source() {
    let policy = SpendBudgetPolicy;
    assert_eq!(
        policy.member_budget_source(Some("custom"), Some("default")),
        MemberBudgetSource::Custom
    );
    assert_eq!(
        policy.member_budget_source(None, Some("default")),
        MemberBudgetSource::TeamDefault
    );
    assert_eq!(
        policy.member_budget_source(Some("default"), Some("default")),
        MemberBudgetSource::TeamDefault
    );
    assert_eq!(
        policy.member_budget_source(None, None),
        MemberBudgetSource::NoBudget
    );
}

#[test]
fn status_from_code_parses_known_statuses() {
    assert_eq!(status_from_code("404"), StatusCode::NOT_FOUND);
    assert_eq!(status_from_code("nonsense"), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn error_response_renders_the_proxy_exception() {
    let response = error_response(TeamInfoError::<Infallible>::DatabaseNotConnected);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the error body reads");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("the error body is JSON");
    assert_eq!(value["error"]["code"], "500");
    assert_eq!(value["error"]["type"], "auth_error");
    assert_eq!(value["error"]["param"], "None");
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Database not connected"))
    );
}
