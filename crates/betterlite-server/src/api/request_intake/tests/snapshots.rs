#![cfg(test)]

use axum::http::StatusCode;
use betterlite_auth::budget_snapshots::{
    OrgBudgetSnapshot, TeamBudgetSnapshot, UserBudgetSnapshot,
};
use rust_decimal::Decimal;
use tokio::net::TcpListener;

use super::harness::{auth_for, exchange, key, listener_fixture, post};
use super::{AUTH_HEADERS, CHAT, json, object_field, slot_of, text};
use super::{facts, request_fixture, run_core};

#[test]
fn null_secondary_metadata_is_removed() {
    let fixture = request_fixture("http://127.0.0.1:9/v1", "");
    let body =
        json(r#"{"model":"g","messages":[],"metadata":{"tenant":"kept"},"litellm_metadata":null}"#);
    let result = run_core(&fixture, body, facts(), "{}");
    assert!(!result.data.contains_key("litellm_metadata"));
    assert_eq!(text(slot_of(&result), "tenant"), Some("kept"));
}

#[tokio::test]
async fn http_snapshot_carries_context() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let fixture = listener_fixture(
        &listener,
        "general_settings:\n  forward_llm_provider_auth_headers: true\n",
    );
    let auth = auth_for(key(r#"{"api_key":"sk-snapshot"}"#));
    let path = "/v1/chat/completions?api-version=2024-06-01&source=a%20b";
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post(path, &json(CHAT), &AUTH_HEADERS),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    sent.expect("provider called");
    let result = fixture.recorder.single();
    let snapshot = object_field(&result.data, "proxy_server_request");
    let expected_url = "http://proxy.local/v1/chat/completions?api-version=2024-06-01&source=a%20b";
    assert_eq!(text(snapshot, "url"), Some(expected_url));
    assert_eq!(text(snapshot, "method"), Some("POST"));
    assert_eq!(text(slot_of(&result), "endpoint"), Some(expected_url));
    let safe = object_field(snapshot, "headers");
    assert_eq!(text(safe, "x-api-key"), Some("***REDACTED***"));
    let body_metadata = object_field(object_field(snapshot, "body"), "metadata");
    assert_eq!(object_field(body_metadata, "headers"), safe);
    let requester = object_field(slot_of(&result), "requester_metadata");
    assert_eq!(object_field(requester, "headers"), safe);
}

#[tokio::test]
async fn authenticated_budget_snapshots() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let fixture = listener_fixture(&listener, "");
    let mut authenticated = key(r#"{"api_key":"sk-carried"}"#);
    authenticated.extra.team_budget_snapshot = Some(TeamBudgetSnapshot {
        budget_reset_at: None,
        max_budget: Some(Decimal::from(20_i64)),
    });
    authenticated.extra.user_budget_snapshot = Some(UserBudgetSnapshot {
        budget_reset_at: None,
        max_budget: Some(Decimal::from(30_i64)),
        user_alias: Some(String::from("carried-user")),
    });
    authenticated.extra.org_budget_snapshot = Some(OrgBudgetSnapshot {
        spend: Decimal::new(125, 2),
        max_budget: Some(Decimal::from(40_i64)),
    });
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth_for(authenticated),
        post("/v1/chat/completions", &json(CHAT), &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    sent.expect("provider called");
    let result = fixture.recorder.single();
    let slot = slot_of(&result);
    assert_eq!(
        slot.get("user_api_key_team_table_max_budget"),
        Some(&json("20"))
    );
    assert_eq!(
        slot.get("user_api_key_user_table_max_budget"),
        Some(&json("30"))
    );
    assert_eq!(
        slot.get("user_api_key_team_budget_reset_at"),
        Some(&json("null"))
    );
    assert_eq!(
        slot.get("user_api_key_user_budget_reset_at"),
        Some(&json("null"))
    );
    assert_eq!(text(slot, "user_api_key_user_alias"), Some("carried-user"));
    assert_eq!(slot.get("user_api_key_org_spend"), Some(&json("1.25")));
    assert_eq!(slot.get("user_api_key_org_max_budget"), Some(&json("40")));
}
