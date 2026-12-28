#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::rows::{RowFields, ServerUpdate};
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_server_encoding::request::FieldsSet;
use betterlite_db::mcp_stored_contracts::{JsonValue, MAX_STORED_BYTES};
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::server_payload::request::{NewMCPServerRequest, UpdateMCPServerRequest};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_mcp::mcp::server_admin::ports::{
    McpServerStore as _, McpTokenMaintenance as _,
};
use betterlite_server_mcp::mcp::server_writes::store::PostgresServerWrites;
use betterlite_server_mcp::mcp::server_writes::{
    ChildTable, ServerWriteError, ServerWriteStore as _,
};
use chrono::DateTime;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{CheckedWrites, Store, check_credentials};
use crate::app::mcp::server_admin::tests::{CREATE, SERVER, config, database_state, send};
use crate::app::mcp::state::McpState;
use crate::routes::tests::{router, state_for};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

fn store_for(state: &Arc<ServerState>) -> Store {
    let mcp = McpState::shared(state);
    Store {
        credentials: Arc::clone(&mcp.tokens.credentials),
        caches: Arc::clone(&mcp.tokens.caches),
        publish: redis_config_change_publisher(None),
    }
}

#[tokio::test]
async fn update_refuses_a_key_absent_from_the_validated_model_before_writing() {
    let state = state_for(&config());
    let store = store_for(&state);
    let payload: UpdateMCPServerRequest = serde_json::from_str(CREATE).unwrap();
    let fields = FieldsSet::from(["server_id".to_owned(), "approval_status".to_owned()]);
    let error = store.update(&payload, "admin", &fields).await.unwrap_err();
    assert!(matches!(error, ServerWriteError::UnknownColumn { name } if name == "approval_status"));
}

#[tokio::test]
async fn coerced_fields_are_persisted_without_defaults() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let body = r#"{"server_id":"docs","allow_all_keys":"off","max_concurrent_requests":"2.00"}"#;
    send(&app, "PUT", SERVER, body, StatusCode::ACCEPTED).await;
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert!(!row.allow_all_keys.0);
    assert_eq!(row.max_concurrent_requests, Some(2));
    assert_eq!(row.description.as_deref(), Some("before"));
    db.close().await;
}

#[rstest]
#[case::large_metadata(format!(r#""mcp_info":{{"notes":"{}"}}"#, "x".repeat(MAX_STORED_BYTES)))]
#[case::marker(r#""mcp_info":{"$serde_json::private::Number":"1"}"#.to_owned())]
#[case::marker_header(r#""static_headers":{"$serde_json::private::Number":"1"}"#.to_owned())]
#[case::wide_integer(r#""max_concurrent_requests":9223372036854775808"#.to_owned())]
#[case::large_list(format!(r#""args":["{}"]"#, "x".repeat(MAX_STORED_BYTES)))]
#[tokio::test]
async fn valid_fields_reach_the_non_admin_role_check(#[case] field: String) {
    let db = AgentDatabase::start().await;
    let app = router(database_state(&db), Router::new(), Router::new());
    let caller = caller_through_key_stage(r#"{"user_id":"reader","user_role":"internal_user"}"#);
    let body = format!(r#"{{"server_id":"docs",{field}}}"#);
    let request = Request::put(SERVER)
        .extension(caller)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let reply = to_bytes(response.into_body(), 0x1000).await.unwrap();
    assert_eq!(
        &*reply,
        br#"{"detail":{"error":"Call not allowed to update MCP server. User is not a proxy admin. route=PUT /v1/mcp/server"}}"#
    );
    db.close().await;
}

#[rstest]
#[case::nested(r#"{"notes":[{"$serde_json::private::Number":"1"}]}"#)]
#[case::root(r#"{"$serde_json::private::Number":"1"}"#)]
#[case::numeric(r#"{"notes":[1,1.25,{"$serde_json::private::Number":"2"}]}"#)]
#[tokio::test]
async fn metadata_round_trips_as_supplied(#[case] metadata: &str) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let body = format!(r#"{{"server_id":"docs","mcp_info":{metadata}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::ACCEPTED).await;
    let response = str::from_utf8(&reply).unwrap();
    assert!(response.contains(r#""$serde_json::private::Number":""#));
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(serde_json::to_string(&row.mcp_info).unwrap(), metadata);
    assert_eq!(row.description.as_deref(), Some("before"));
    db.close().await;
}

#[derive(Deserialize)]
struct MetadataReply {
    mcp_info: Notes,
}

#[derive(Deserialize)]
struct Notes {
    first: String,
    second: String,
}

#[tokio::test]
async fn two_half_megabyte_values_survive_the_update_and_reload() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let first = "a".repeat(0x0008_0000);
    let second = "b".repeat(0x0008_0000);
    let metadata = format!(r#"{{"first":"{first}","second":"{second}"}}"#);
    let body = format!(r#"{{"server_id":"docs","mcp_info":{metadata}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::ACCEPTED).await;
    let response: MetadataReply = serde_json::from_slice(&reply).unwrap();
    assert_eq!(response.mcp_info.first, first);
    assert_eq!(response.mcp_info.second, second);
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(serde_json::to_string(&row.mcp_info).unwrap(), metadata);
    assert_eq!(row.description.as_deref(), Some("before"));
    db.close().await;
}

#[rstest]
#[case::stored_auth(
    "docs",
    r#""dcr_bridge":true,"#,
    StatusCode::BAD_REQUEST,
    "stored auth_type: 'none'"
)]
#[case::missing(
    "missing",
    "",
    StatusCode::NOT_FOUND,
    "MCP Server not found, passed server_id=missing"
)]
#[case::alias_conflict(
    "docs",
    r#""alias":"Other Search","#,
    StatusCode::BAD_REQUEST,
    "alias 'Other_Search' already exists (server_id=other)"
)]
#[case::missing_alias_conflict(
    "missing",
    r#""alias":"other_search","#,
    StatusCode::BAD_REQUEST,
    "alias 'other_search' already exists (server_id=other)"
)]
#[case::name_conflict(
    "docs",
    r#""server_name":"OTHER_SEARCH","alias":"free","#,
    StatusCode::BAD_REQUEST,
    "server_name 'OTHER_SEARCH' already exists (server_id=other)"
)]
#[case::clear_reveals_name(
    "docs",
    r#""alias":null,"#,
    StatusCode::BAD_REQUEST,
    "server_name 'docs_search' already exists (server_id=other)"
)]
#[case::empty_alias(
    "docs",
    r#""alias":"","#,
    StatusCode::BAD_REQUEST,
    "server_name 'docs_search' already exists (server_id=other)"
)]
#[case::dcr_before_alias(
    "docs",
    r#""alias":"other_search","dcr_bridge":true,"#,
    StatusCode::BAD_REQUEST,
    "stored auth_type: 'none'"
)]
#[tokio::test]
async fn server_checks_precede_metadata_storage_limits(
    #[case] id: &str,
    #[case] extra: &str,
    #[case] status: StatusCode,
    #[case] reason: &str,
) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    let create = r#"{"server_id":"docs","server_name":"docs_search","transport":"http","url":"https://mcp.example.test/mcp","auth_type":"none"}"#;
    send(&app, "POST", SERVER, create, StatusCode::CREATED).await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPServerTable" (server_id, alias, server_name, mcp_access_groups)
           VALUES ('other', 'other_search', 'DOCS_SEARCH', '{}')"#,
    )
    .await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    let notes = "x".repeat(MAX_STORED_BYTES);
    let body = format!(r#"{{"server_id":"{id}",{extra}"mcp_info":{{"notes":"{notes}"}}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, status).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.starts_with(r#"{"detail":{"error":""#));
    assert!(message.contains(reason));
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(row.mcp_info, before.mcp_info);
    assert_eq!(row.updated_at, before.updated_at);
    assert!(store.get_server("missing").await.unwrap().is_none());
    db.close().await;
}

#[rstest]
#[case::unchanged("", StatusCode::UNPROCESSABLE_ENTITY, "storage limit")]
#[case::clear(
    r#""alias":null,"#,
    StatusCode::BAD_REQUEST,
    "server_name 'docs_search' already exists (server_id=other)"
)]
#[tokio::test]
async fn failed_snapshot_is_not_an_absent_server(
    #[case] extra: &str,
    #[case] status: StatusCode,
    #[case] reason: &str,
) {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPServerTable" (server_id, mcp_access_groups, mcp_info, server_name, alias)
           VALUES ('docs', '{}', '{"protocol_version":"invalid"}', 'docs_search', 'original'),
                  ('other', '{}', '{}', 'elsewhere', 'DOCS_SEARCH')"#,
    )
    .await;
    let state = database_state(&db);
    let store = store_for(&state);
    store.get_server("docs").await.unwrap_err();
    let app = router(state, Router::new(), Router::new());
    let notes = "x".repeat(MAX_STORED_BYTES);
    let body = format!(r#"{{"server_id":"docs",{extra}"mcp_info":{{"notes":"{notes}"}}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, status).await;
    assert!(str::from_utf8(&reply).unwrap().contains(reason));
    let client = db.store().session().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT alias FROM "LiteLLM_MCPServerTable" WHERE server_id = 'docs'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "original");
    drop(client);
    db.close().await;
}

#[rstest]
#[case::existing(
    "",
    StatusCode::UNPROCESSABLE_ENTITY,
    r#""loc":["body","credentials"]"#
)]
#[case::free_alias(
    r#""alias":"free","#,
    StatusCode::UNPROCESSABLE_ENTITY,
    r#""loc":["body","credentials"]"#
)]
#[case::conflict(
    r#""alias":"hidden","#,
    StatusCode::BAD_REQUEST,
    "alias 'hidden' already exists (server_id=other)"
)]
#[tokio::test]
async fn oversized_client_secret_respects_identifier_checks(
    #[case] extra: &str,
    #[case] status: StatusCode,
    #[case] reason: &str,
    #[values((8, 0x000c_8000), (409_600, 409_600))] sizes: (usize, usize),
) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    seed_identifier_cases(&db, &app).await;
    let id = "a".repeat(sizes.0);
    let initial = format!(r#"{{"server_id":"docs","credentials":{{"client_id":"{id}"}}}}"#);
    send(&app, "PUT", SERVER, &initial, StatusCode::ACCEPTED).await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    let original = before.credentials.unwrap().client_id.unwrap().unwrap();
    let secret = "x".repeat(sizes.1);
    let body =
        format!(r#"{{"server_id":"docs",{extra}"credentials":{{"client_secret":"{secret}"}}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, status).await;
    assert!(str::from_utf8(&reply).unwrap().contains(reason));
    let after = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(after.alias, before.alias);
    let credentials = after.credentials.unwrap();
    assert!(credentials.client_secret.is_none());
    assert!(credentials.client_id.unwrap().unwrap() == original);
    let retry = r#"{"server_id":"docs","credentials":{"client_secret":"small"}}"#;
    send(&app, "PUT", SERVER, retry, StatusCode::ACCEPTED).await;
    db.close().await;
}

#[rstest]
#[case::first_over(786_372)]
#[case::inner_at_limit(786_377)]
#[tokio::test]
async fn credential_json_wrapper_counts_toward_the_next_edit_limit(#[case] length: usize) {
    let db = AgentDatabase::start().await;
    let app = router(database_state(&db), Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let update = |size| {
        let secret = "x".repeat(size);
        format!(r#"{{"server_id":"docs","credentials":{{"client_secret":"{secret}"}}}}"#)
    };
    // XSalsa20Poly1305 padding leaves two bytes free in the quoted JSON at this size.
    let valid = update(786_371);
    send(&app, "PUT", SERVER, &valid, StatusCode::ACCEPTED).await;
    let oversized = update(length);
    let rejected = send(
        &app,
        "PUT",
        SERVER,
        &oversized,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let message = str::from_utf8(&rejected).unwrap();
    assert!(message.contains(r#""loc":["body","credentials"]"#));
    send(&app, "PUT", SERVER, &update(1), StatusCode::ACCEPTED).await;
    db.close().await;
}

#[test]
fn credential_blob_accepts_the_exact_storage_limit() {
    let wrapper = JsonValue::String(r#"{"client_secret":""}"#.to_owned());
    let overhead = serde_json::to_vec(&wrapper).unwrap().len();
    let secret = "x".repeat(MAX_STORED_BYTES.checked_sub(overhead).unwrap());
    let blob = JsonValue::String(format!(r#"{{"client_secret":"{secret}"}}"#));
    assert_eq!(serde_json::to_vec(&blob).unwrap().len(), MAX_STORED_BYTES);
    check_credentials(&ServerUpdate {
        server_id: "docs".to_owned(),
        data: RowFields(BTreeMap::from([("credentials", blob)])),
    })
    .unwrap();
}

#[rstest]
#[case::headers("static_headers", r#"{"REGION":"VALUE"}"#, 0x000b_ffc5)]
#[case::environment("env", r#"{"REGION":"VALUE"}"#, 0x000b_ffc5)]
#[case::global(
    "env_vars",
    r#"[{"name":"REGION","scope":"global","value":"VALUE"}]"#,
    0x000b_ffd8
)]
#[case::default_global("env_vars", r#"[{"name":"REGION","value":"VALUE"}]"#, 0x000b_ffd8)]
#[tokio::test]
async fn encrypted_settings_stay_readable_after_oversized_updates(
    #[case] field: &str,
    #[case] template: &str,
    #[case] capacity: usize,
) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let body = format!(r#"{{"server_id":"docs","{field}":{template}}}"#);
    let retained = "a".repeat(capacity);
    let valid = body.replace("VALUE", &retained);
    let accepted = send(&app, "PUT", SERVER, &valid, StatusCode::ACCEPTED).await;
    assert!(str::from_utf8(&accepted).unwrap().contains(&retained));
    let before = store.get_server("docs").await.unwrap().unwrap();
    assert!(serde_json::to_string(&before).unwrap().contains(&retained));
    let large = body.replace("VALUE", &"b".repeat(0x000c_8000));
    let reply = send(
        &app,
        "PUT",
        SERVER,
        &large,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(&format!(r#""loc":["body","{field}"]"#)));
    assert!(message.contains("storage limit"));
    let after = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(before.updated_at, after.updated_at);
    let rows = store.get_all_servers().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(serde_json::to_string(&rows[0]).unwrap().contains(&retained));
    db.close().await;
}

#[tokio::test]
async fn fresh_registry_decrypts_stored_globals_once() {
    let db = AgentDatabase::start().await;
    let app = router(database_state(&db), Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let body = r#"{"server_id":"docs","env_vars":[
        {"name":"FIRST","value":"implicit global"},
        {"name":"SECOND","scope":"global","value":"explicit global"},
        {"name":"THIRD","scope":"user","value":"user placeholder"}
    ]}"#;
    send(&app, "PUT", SERVER, body, StatusCode::ACCEPTED).await;
    let stored = stored_variables(&db).await;
    assert!(!stored.contains("implicit global"));
    assert!(!stored.contains("explicit global"));
    let expected = ["implicit global", "explicit global", "user placeholder"];
    let fresh = database_state(&db);
    let mut listed = store_for(&fresh).get_all_servers().await.unwrap();
    assert_eq!(listed.len(), 1);
    let listed_vars = listed.pop().unwrap().env_vars.unwrap();
    let listed_values: Vec<_> = listed_vars
        .iter()
        .map(|entry| entry.value.as_str())
        .collect();
    assert_eq!(listed_values, expected);
    let registry = &fresh.shared.mcp_registry;
    assert!(registry.servers.read().await.get_registry().is_empty());
    registry.reload_servers_from_database().await.unwrap();
    {
        let live = registry.servers.read().await;
        let server = live.server_by_id("docs", None).unwrap();
        let entries = server.fields.env_vars.as_ref().unwrap();
        let runtime_values: Vec<_> = entries.iter().map(|entry| entry.get("value")).collect();
        let expected_values = expected.map(|value| JsonValue::String(value.to_owned()));
        assert_eq!(runtime_values, expected_values.each_ref().map(Some));
    }
    db.close().await;
}

#[tokio::test]
async fn escaped_global_value_is_rejected_before_writing() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    let escaped = serde_json::to_string(&"\\".repeat(0x0008_0000)).unwrap();
    let body = format!(
        r#"{{"server_id":"docs","description":"changed","env_vars":[{{"name":"REGION","scope":"global","value":{escaped}}}]}}"#
    );
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(r#""loc":["body","env_vars"]"#));
    assert!(message.contains("storage limit"));
    let after = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(after.env_vars, before.env_vars);
    assert_eq!(after.description, before.description);
    db.close().await;
}

#[tokio::test]
async fn global_value_limits_apply_individually_and_exclude_user_scope() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let first = "a".repeat(0x0008_0000);
    let second = "b".repeat(0x0008_0000);
    let user = "c".repeat(0x000c_8000);
    let body = format!(
        r#"{{"server_id":"docs","env_vars":[{{"name":"FIRST","value":"{first}"}},
        {{"name":"SECOND","scope":"global","value":"{second}"}},
        {{"name":"THIRD","scope":"user","value":"{user}"}}]}}"#
    );
    send(&app, "PUT", SERVER, &body, StatusCode::ACCEPTED).await;
    let encrypted = stored_variables(&db).await;
    assert!(!encrypted.contains(&first));
    assert!(!encrypted.contains(&second));
    let row = store.get_server("docs").await.unwrap().unwrap();
    let values = row.env_vars.unwrap();
    assert_eq!(values.len(), 3);
    assert_eq!(values[0].value, first);
    assert_eq!(values[1].value, second);
    assert_eq!(values[2].value, user);
    db.close().await;
}

#[tokio::test]
async fn supplied_columns_survive_reload_without_nested_defaults() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let body = r#"{"server_id":"docs","env_vars":[{"name":"REGION","description":null}],
        "tool_name_to_display_name":{"lookup":"display"},
        "tool_name_to_description":{"$serde_json::private::Number":"1"},
        "credentials":{"scopes":["read"]}}"#;
    send(&app, "PUT", SERVER, body, StatusCode::ACCEPTED).await;
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(
        row.tool_name_to_display_name
            .unwrap()
            .get("lookup")
            .unwrap(),
        "display"
    );
    assert_eq!(
        row.tool_name_to_description
            .unwrap()
            .get("$serde_json::private::Number")
            .unwrap(),
        "1"
    );
    assert_eq!(row.credentials.unwrap().scopes.unwrap().unwrap(), ["read"]);
    assert_eq!(
        stored_variables(&db).await,
        r#"[{"description":null,"name":"REGION"}]"#
    );
    db.close().await;
}

async fn stored_variables(db: &AgentDatabase) -> String {
    let client = db.store().session().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT "env_vars" #>> '{}' FROM "LiteLLM_MCPServerTable" WHERE server_id = 'docs'"#,
            &[],
        )
        .await
        .unwrap();
    row.get(0)
}

async fn seed_identifier_cases(db: &AgentDatabase, app: &Router) {
    let create = CREATE.replace(
        r#""server_name":"docs_search""#,
        r#""server_name":"hidden","alias":"docs_search""#,
    );
    send(app, "POST", SERVER, &create, StatusCode::CREATED).await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPServerTable" (server_id, alias, approval_status, mcp_access_groups)
           VALUES ('draft', 'reserved', 'draft', '{}'), ('other', 'HIDDEN', 'active', '{}')"#,
    )
    .await;
}

#[rstest]
#[case::wide_integer(
    "",
    "max_concurrent_requests",
    "9223372036854775808",
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::above_column_max(
    "",
    "max_concurrent_requests",
    "2147483648",
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::below_column_min(
    "",
    "max_concurrent_requests",
    "-2147483649",
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::alias_before_column_limit(
    r#""alias":"hidden","#,
    "max_concurrent_requests",
    "2147483648",
    StatusCode::BAD_REQUEST
)]
#[case::storage("", "mcp_info", r#"{"notes":"X"}"#, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::own_alias(
    r#""alias":"docs_search","#,
    "mcp_info",
    r#"{"notes":"X"}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::draft_alias(
    r#""alias":"reserved","#,
    "mcp_info",
    r#"{"notes":"X"}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::cleared_name(
    r#""server_name":null,"alias":null,"#,
    "mcp_info",
    r#"{"notes":"X"}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::invalid_name(
    r#""server_name":"bad-name","#,
    "mcp_info",
    r#"{"notes":"X"}"#,
    StatusCode::BAD_REQUEST
)]
#[case::large_map(
    "",
    "tool_name_to_description",
    r#"{"a":"X","b":"X"}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::large_list("", "allowed_tools", r#"["X","X"]"#, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::large_text("", "instructions", r#""X""#, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::credentials(
    "",
    "credentials",
    r#"{"scopes":["X","X"]}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[tokio::test]
async fn admin_writes_never_omit_oversized_fields(
    #[case] extra: &str,
    #[case] field: &str,
    #[case] template: &str,
    #[case] status: StatusCode,
) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    seed_identifier_cases(&db, &app).await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(before.server_name.as_deref(), Some("hidden"));
    assert_eq!(before.alias.as_deref(), Some("docs_search"));
    let length = MAX_STORED_BYTES
        .checked_div(template.matches('X').count())
        .unwrap_or_default();
    let value = template.replace('X', &"x".repeat(length));
    let body =
        format!(r#"{{"server_id":"docs","description":"changed",{extra}"{field}":{value}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, status).await;
    let message = str::from_utf8(&reply).unwrap();
    if status == StatusCode::BAD_REQUEST {
        assert!(message.contains("error"));
    } else {
        assert_eq!(
            message,
            format!(
                r#"{{"detail":[{{"type":"value_error","loc":["body","{field}"],"msg":"MCP server field exceeds the storage limit"}}]}}"#
            )
        );
    }
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(row.description, before.description);
    assert_eq!(row.mcp_info, before.mcp_info);
    assert_eq!(row.max_concurrent_requests, before.max_concurrent_requests);
    assert_eq!(row.updated_at, before.updated_at);
    db.close().await;
}

#[rstest]
#[case::maximum(i64::from(i32::MAX))]
#[case::minimum(i64::from(i32::MIN))]
#[tokio::test]
async fn concurrency_limit_fits_the_database_column(#[case] limit: i64) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let body = format!(r#"{{"server_id":"docs","max_concurrent_requests":{limit}}}"#);
    send(&app, "PUT", SERVER, &body, StatusCode::ACCEPTED).await;
    let row = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(row.max_concurrent_requests, Some(limit));
    db.close().await;
}

#[tokio::test]
async fn duplicate_descriptions_are_rejected_without_writing() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    let duplicate = r#"{"server_id":"docs","description":"first","description":"last"}"#;
    let reply = send(
        &app,
        "PUT",
        SERVER,
        duplicate,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains("duplicate field"));
    assert!(message.contains("description"));
    let after = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(after.description.as_deref(), Some("before"));
    assert_eq!(after.updated_at, before.updated_at);
    db.close().await;
}

#[rstest]
#[case::scope_typo(
    r#"{"server_id":"docs","description":"changed","env_vars":[{"name":"REGION","scoep":"user"}]}"#,
    r#""loc":["body","env_vars",0,"scoep"]"#,
    "Unsupported"
)]
#[case::duplicate_header(
    r#"{"server_id":"docs","description":"changed","static_headers":{"Authorization":"one","Authorization":"two"}}"#,
    r#""loc":["body","static_headers","Authorization"]"#, "duplicate field"
)]
#[tokio::test]
async fn nested_typos_and_duplicate_headers_leave_the_server_unchanged(
    #[case] body: &'static str,
    #[case] location: &str,
    #[case] reason: &str,
) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(location));
    assert!(message.contains(reason));
    let after = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(after.description, before.description);
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(after.env_vars, before.env_vars);
    assert_eq!(
        after.static_headers.is_some(),
        before.static_headers.is_some()
    );
    db.close().await;
}

#[tokio::test]
async fn rejected_updates_preserve_approval_and_submission_metadata() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let store = store_for(&state);
    let app = router(state, Router::new(), Router::new());
    let create = r#"{"server_id":"docs","server_name":"docs_search","transport":"http","url":"https://mcp.example.test/mcp","description":"before","approval_status":"pending_review"}"#;
    send(&app, "POST", SERVER, create, StatusCode::CREATED).await;
    db.run(
        r#"UPDATE "LiteLLM_MCPServerTable" SET submitted_by = 'alice',
        submitted_at = '2026-01-02 03:04:05' WHERE server_id = 'docs'"#,
    )
    .await;
    let before = store.get_server("docs").await.unwrap().unwrap();
    assert!(before.submitted_at.is_some());
    let echo = r#"{"server_id":"docs","description":"changed","approval_status":"active"}"#;
    let reply = send(&app, "PUT", SERVER, echo, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert!(str::from_utf8(&reply).unwrap().contains("approval_status"));
    let after = store.get_server("docs").await.unwrap().unwrap();
    assert_eq!(after.description.as_deref(), Some("before"));
    assert_eq!(after.approval_status.as_deref(), Some("active"));
    assert_eq!(after.submitted_by.as_deref(), Some("alice"));
    assert_eq!(after.submitted_at, before.submitted_at);
    db.close().await;
}

#[tokio::test]
async fn absent_database_errors_keep_their_source() {
    let state = state_for(&config());
    let store = store_for(&state);
    assert!(matches!(
        store.get_server("docs").await,
        Err(McpTableError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        store.get_all_servers().await,
        Err(McpTableError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        store.purge("docs").await,
        Err(TokenResolutionError::Table(McpTableError::Database(
            DbError::NoDbConnected
        )))
    ));
    let request: NewMCPServerRequest = serde_json::from_str(CREATE).unwrap();
    assert!(matches!(
        store.create(&request, "admin").await,
        Err(ServerWriteError::Table(McpTableError::Database(
            DbError::NoDbConnected
        )))
    ));
}

#[tokio::test]
async fn checked_writes_forward_database_failures() {
    let offline = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let writes = CheckedWrites(PostgresServerWrites {
        client: offline.client(),
        publish: redis_config_change_publisher(None),
    });
    let errors = [
        writes.find_drafts().await.unwrap_err(),
        writes
            .find_draft_updated_since("docs", DateTime::UNIX_EPOCH)
            .await
            .unwrap_err(),
        writes
            .create_server(RowFields::texts(&[("server_id", "docs")]))
            .await
            .unwrap_err(),
        writes.delete_server("docs").await.unwrap_err(),
        writes.credential_user_ids("docs").await.unwrap_err(),
        writes
            .delete_children(ChildTable::Credential, "docs")
            .await
            .unwrap_err(),
    ];
    assert!(errors.iter().all(|error| matches!(
        error,
        McpTableError::Database(DbError::NoDbConnected)
            | McpTableError::Table(TableError::Database(DbError::NoDbConnected))
    )));
}

#[tokio::test]
async fn reads_distinguish_drafts_and_purge_counts_only_the_requested_grants() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPServerTable" (server_id, approval_status, mcp_access_groups)
        VALUES ('docs', 'active', '{}'), ('draft', 'draft', '{}');
        INSERT INTO "LiteLLM_MCPUserCredentials" (id, user_id, server_id, credential_b64)
        VALUES ('a', 'amy', 'docs', encode('{"type":"oauth2"}', 'base64')),
               ('b', 'ben', 'docs', encode('{"type":"oauth2"}', 'base64')),
               ('c', 'amy', 'other', encode('{"type":"oauth2"}', 'base64'))"#,
    )
    .await;
    let state = database_state(&db);
    let store = store_for(&state);
    let draft = store.get_server("draft").await.unwrap().unwrap();
    assert_eq!(draft.approval_status.as_deref(), Some("draft"));
    let active = store.get_all_servers().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].server_id, "docs");
    assert_eq!(store.purge("docs").await.unwrap(), 2);
    assert_eq!(store.purge("docs").await.unwrap(), 0);
    assert_eq!(store.purge("other").await.unwrap(), 1);
    db.close().await;
}
