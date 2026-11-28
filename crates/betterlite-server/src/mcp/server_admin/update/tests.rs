#![cfg(test)]

use std::collections::BTreeSet;

use axum::http::StatusCode;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;

use super::super::tests::support::{
    ADMIN_KEY, BASE_ROW, Fixture, OAUTH2_ROW, SERVER_ONE, UPDATE_BODY, UPDATE_PATH, UpdateBehavior,
    admin, call, capture, context, put, viewer,
};
use super::super::{DATABASE_WITH_DOCS_MESSAGE, DISCOVERY_NOT_ELIGIBLE, UPDATE_FORBIDDEN};

const INVALID_NAME_BODY: &str = r#"{"server_id":"test-srv-1","server_name":"bad:name"}"#;
const DISCOVERY_ONLY: &str = r#"{"server_id":"test-srv-1","per_server_oauth_discovery":true}"#;
const DISCOVERY_WITH_PAYLOAD_VALUES: &str = r#"{"server_id":"test-srv-1","per_server_oauth_discovery":true,"auth_type":"oauth2","oauth2_flow":"authorization_code"}"#;
const DCR_ONLY: &str = r#"{"server_id":"test-srv-1","dcr_bridge":true}"#;
const DCR_WITH_PASSTHROUGH: &str =
    r#"{"server_id":"test-srv-1","dcr_bridge":true,"auth_type":"true_passthrough"}"#;
const DCR_FALSE: &str = r#"{"server_id":"test-srv-1","dcr_bridge":false}"#;
const MISSING_SERVER_ID: &str = r#"{"description":"no id"}"#;
const ID_JAG_UPDATE: &str = r#"{"server_id":"test-srv-1","auth_type":"oauth2_id_jag"}"#;

fn dcr_message(stored: &str) -> String {
    format!(
        "dcr_bridge is only supported for auth_type true_passthrough or oauth_delegate (stored auth_type: {stored}). Include the server's auth_type in the update payload or configure one of the client-forwarded token modes first."
    )
}

#[tokio::test]
async fn update_answers_202_with_the_redacted_row() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let row: McpServerTable = reply.json();
    assert_eq!(row.server_id, "test-srv-1");
    assert_eq!(row.description.as_deref(), Some("updated description"));
    assert!(row.mcp_info.is_some());
    assert_eq!(
        fixture.journal(),
        vec![
            "store.get_server:test-srv-1",
            "store.update:test-srv-1",
            "registry.update:test-srv-1",
            "registry.reload",
            "public.get",
        ]
    );
}

#[tokio::test]
async fn update_warns_when_an_id_jag_server_outruns_sso() {
    let fixture = Fixture::new();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), ID_JAG_UPDATE),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(captured.text().contains(
        "MCP server test-srv-1 is registered with auth_type=oauth2_id_jag, but no SSO provider is configured"
    ));
}

#[tokio::test]
async fn update_requires_a_database_before_the_gate() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&viewer()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        DATABASE_WITH_DOCS_MESSAGE
    );
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn update_validates_the_name_before_the_gate() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&viewer()), INVALID_NAME_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "Server name cannot contain ':'. Use an alternative character instead Found: bad:name"
    );
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn update_refuses_a_view_only_admin_before_the_snapshot() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&viewer()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), UPDATE_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn update_refuses_a_request_without_a_key() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), put(UPDATE_PATH, None, UPDATE_BODY)).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), UPDATE_FORBIDDEN);
}

#[tokio::test]
async fn update_snapshots_the_row_before_writing() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    let journal = fixture.journal();
    assert_eq!(journal[0], "store.get_server:test-srv-1");
    assert_eq!(journal[1], "store.update:test-srv-1");
    assert!(journal.contains(&String::from("tokens.identity_changed")));
}

#[tokio::test]
async fn update_read_failure_is_logged_and_the_write_goes_on() {
    let fixture = Fixture::new();
    fixture.store().fail_reads();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(captured.text().contains(
        "MCP server test-srv-1: could not snapshot the pre-update record; skipping the stale-token check: the stored MCP server row has no server_id"
    ));
    assert!(
        !fixture
            .journal()
            .contains(&String::from("tokens.identity_changed"))
    );
}

#[tokio::test]
async fn update_discovery_uses_payload_values_for_sent_fields() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DISCOVERY_WITH_PAYLOAD_VALUES),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn update_discovery_uses_stored_values_for_omitted_fields() {
    let fixture = Fixture::new();
    fixture.store().seed(OAUTH2_ROW);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DISCOVERY_ONLY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn update_discovery_rejects_an_ineligible_stored_row() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DISCOVERY_ONLY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail().get("error").unwrap(), DISCOVERY_NOT_ELIGIBLE);
    assert_eq!(fixture.journal(), vec!["store.get_server:test-srv-1"]);
}

#[tokio::test]
async fn update_discovery_rejects_a_failed_snapshot() {
    let fixture = Fixture::new();
    fixture.store().fail_reads();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DISCOVERY_ONLY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail().get("error").unwrap(), DISCOVERY_NOT_ELIGIBLE);
}

#[tokio::test]
async fn update_discovery_is_skipped_when_the_flag_is_absent() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn update_discovery_passes_when_the_store_has_no_snapshot() {
    let fixture = Fixture::new();
    fixture.store().update_with(UpdateBehavior::Missing);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DISCOVERY_ONLY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn update_dcr_reads_the_stored_auth_type() {
    let fixture = Fixture::new();
    fixture.store().seed(OAUTH2_ROW);
    let reply = call(fixture.router(), put(UPDATE_PATH, Some(&admin()), DCR_ONLY)).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        &dcr_message("'oauth2'")
    );
    assert_eq!(fixture.journal(), vec!["store.get_server:test-srv-1"]);
}

#[tokio::test]
async fn update_dcr_accepts_a_delegate_server() {
    let fixture = Fixture::new();
    fixture
        .store()
        .seed(r#"{"server_id":"test-srv-1","transport":"sse","auth_type":"oauth_delegate"}"#);
    let reply = call(fixture.router(), put(UPDATE_PATH, Some(&admin()), DCR_ONLY)).await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn update_dcr_treats_a_failed_snapshot_as_no_stored_auth_type() {
    let fixture = Fixture::new();
    fixture.store().fail_reads();
    let reply = call(fixture.router(), put(UPDATE_PATH, Some(&admin()), DCR_ONLY)).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail().get("error").unwrap(), &dcr_message("None"));
}

#[tokio::test]
async fn update_dcr_prints_none_for_a_missing_stored_auth_type() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    let reply = call(fixture.router(), put(UPDATE_PATH, Some(&admin()), DCR_ONLY)).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail().get("error").unwrap(), &dcr_message("None"));
}

#[tokio::test]
async fn update_dcr_is_skipped_when_the_payload_sets_the_auth_type() {
    let fixture = Fixture::new();
    fixture.store().seed(OAUTH2_ROW);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DCR_WITH_PASSTHROUGH),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn update_dcr_is_skipped_when_the_flag_is_false() {
    let fixture = Fixture::new();
    fixture.store().seed(OAUTH2_ROW);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), DCR_FALSE),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn update_dcr_passes_when_the_store_has_no_snapshot() {
    let fixture = Fixture::new();
    fixture.store().update_with(UpdateBehavior::Missing);
    let reply = call(fixture.router(), put(UPDATE_PATH, Some(&admin()), DCR_ONLY)).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn update_missing_row_is_404() {
    let fixture = Fixture::new();
    fixture.store().update_with(UpdateBehavior::Missing);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "MCP Server not found, passed server_id=test-srv-1"
    );
    assert!(
        !fixture
            .journal()
            .contains(&String::from("registry.update:test-srv-1"))
    );
}

#[tokio::test]
async fn update_conflict_is_400() {
    let fixture = Fixture::new();
    fixture.store().update_with(UpdateBehavior::Conflict);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "An MCP server with server_name 'test-weather' already exists (server_id=test-existing). MCP server names and aliases must be unique, case-insensitive."
    );
}

#[tokio::test]
async fn update_store_error_is_a_generic_500() {
    let fixture = Fixture::new();
    fixture.store().update_with(UpdateBehavior::Fails);
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().message, "Internal server error");
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
}

#[tokio::test]
async fn update_registry_update_failure_is_500() {
    let fixture = Fixture::new();
    fixture.mutator().fail_update();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
    assert!(
        !fixture
            .journal()
            .contains(&String::from("tokens.identity_changed"))
    );
}

#[tokio::test]
async fn update_registry_reload_failure_is_500() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    fixture.mutator().fail_reload();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        !fixture
            .journal()
            .contains(&String::from("tokens.identity_changed"))
    );
}

#[tokio::test]
async fn update_purges_the_tokens_of_a_mint_relevant_change() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    fixture.tokens().mark_identity_changed(true);
    fixture.tokens().purge_removes(2);
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(
        fixture
            .journal()
            .contains(&String::from("tokens.purge:test-srv-1"))
    );
    assert!(captured.text().contains(
        "MCP server test-srv-1: purged 2 stale per-user OAuth token(s) after a mint-relevant config change"
    ));
}

#[tokio::test]
async fn update_skips_the_purge_when_the_identity_did_not_change() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert!(
        !fixture
            .journal()
            .contains(&String::from("tokens.purge:test-srv-1"))
    );
}

#[tokio::test]
async fn update_skips_the_purge_without_a_snapshot() {
    let fixture = Fixture::new();
    fixture.tokens().mark_identity_changed(true);
    call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert!(
        !fixture
            .journal()
            .contains(&String::from("tokens.identity_changed"))
    );
}

#[tokio::test]
async fn update_purge_failure_is_logged_only() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    fixture.tokens().mark_identity_changed(true);
    fixture.tokens().fail_purge();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(captured.text().contains(
        "MCP server test-srv-1: failed to purge stale per-user OAuth tokens after config change"
    ));
}

#[tokio::test]
async fn update_zero_purged_tokens_is_silent() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    fixture.tokens().mark_identity_changed(true);
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(!captured.text().contains("purged"));
}

#[tokio::test]
async fn update_passes_the_raw_body_fields_set_to_the_store() {
    let fixture = Fixture::new();
    let caller = context(ADMIN_KEY);
    call(
        fixture.router(),
        put(UPDATE_PATH, Some(&caller), UPDATE_BODY),
    )
    .await;
    let calls = fixture.store().updated();
    assert_eq!(
        calls[0].fields_set,
        BTreeSet::from([String::from("description"), String::from("server_id")])
    );
    assert_eq!(calls[0].touched_by, "test-admin");
}

#[tokio::test]
async fn update_reports_a_missing_server_id_as_422() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), MISSING_SERVER_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "value_error");
    assert!(issues[0].msg.contains("server_id"));
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn update_rejects_a_body_that_is_not_json() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), put(UPDATE_PATH, Some(&admin()), "{")).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.issues()[0].kind, "json_invalid");
}
