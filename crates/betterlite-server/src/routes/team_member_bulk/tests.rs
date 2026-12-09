#![cfg(test)]
#![allow(
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end, and a route test reuses the response name for the next call it checks"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::body::to_bytes;
use axum::extract::{Extension, Request, State};
use axum::http::{Method, StatusCode, Uri, header};
use axum::routing::post;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_server_management::member_request_contracts::members::TeamMemberAddRequest;
use betterlite_server_management::team_member_bulk::ports::{BulkMemberAdd as _, UserIdentity};
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::team_request_contracts::permissions::PermissionUpdateRequest;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};

use super::BulkState;
use super::body_request;
use super::handlers::{bulk_add, permissions_bulk_update, permissions_list, permissions_update};
use super::managed;
use super::management_call;
use super::member_add::{MemberAddCall, inner_message, message_of, rows, text_of};
use super::respond::{internal_error, missing_query, respond_error, unprocessable};
use super::source_key_of;
use super::team_id_query;
use super::team_permissions;
use crate::auth_context::testing::master_caller;
use crate::management_effects::fixtures::harness::actor_auth;

const MEMBER_ADD_BODY: &[u8] = br#"{"team_id":"t1","members":[{"user_id":"u1","role":"user"}]}"#;
const PERMISSION_UPDATE_BODY: &[u8] =
    br#"{"team_id":"t1","team_member_permissions":["/key/generate"]}"#;
const BULK_PERMISSION_BODY: &[u8] = br#"{"permissions":["/key/generate"],"team_ids":["t1"]}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const fn empty_state() -> BulkState {
    BulkState {
        lookup: None,
        tables: None,
        member_add: None,
        access: None,
        available_teams: AvailableTeams::Absent,
    }
}

// The inner team_member_add route, refusing anything the delegate should not have sent.
async fn member_add_success(request: Request) -> (StatusCode, String) {
    let (parts, _body) = request.into_parts();
    let wrong = parts.method != Method::POST
        || parts.uri.path() != "/team/member_add"
        || parts
            .headers
            .get(header::CONTENT_TYPE)
            .map(header::HeaderValue::as_bytes)
            != Some(&b"application/json"[..]);
    if wrong {
        return (
            StatusCode::BAD_REQUEST,
            String::from(r#"{"detail":{"error":"the inner request is wrong"}}"#),
        );
    }
    (
        StatusCode::OK,
        String::from(
            r#"{"team_id":"t1","updated_users":[{"user_id":"u1","user_email":"one@example.com"}],"updated_team_memberships":[{"user_id":"u1","team_id":"t1"}]}"#,
        ),
    )
}

async fn member_add_failure() -> (StatusCode, String) {
    (
        StatusCode::NOT_FOUND,
        String::from(r#"{"detail":{"error":"team gone"}}"#),
    )
}

#[tokio::test]
async fn unauthenticated_requests_answer_401() {
    let state = Arc::new(empty_state());
    let bulk = bulk_add(
        State(Arc::clone(&state)),
        None,
        None,
        Bytes::from_static(MEMBER_ADD_BODY),
    )
    .await;
    assert_eq!(bulk.status(), StatusCode::UNAUTHORIZED);
    let read = permissions_list(
        State(Arc::clone(&state)),
        Uri::from_static("/team/permissions_list?team_id=t1"),
        None,
        None,
    )
    .await;
    assert_eq!(read.status(), StatusCode::UNAUTHORIZED);
    let update = permissions_update(
        State(Arc::clone(&state)),
        None,
        None,
        Bytes::from_static(PERMISSION_UPDATE_BODY),
    )
    .await;
    assert_eq!(update.status(), StatusCode::UNAUTHORIZED);
    let bulk_update = permissions_bulk_update(
        State(Arc::clone(&state)),
        None,
        None,
        Bytes::from_static(BULK_PERMISSION_BODY),
    )
    .await;
    assert_eq!(bulk_update.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn authenticated_requests_report_the_missing_database() {
    let state = Arc::new(empty_state());
    let auth = actor_auth().unwrap();
    let bulk = bulk_add(
        State(Arc::clone(&state)),
        None,
        Some(Extension(auth.clone())),
        Bytes::from_static(MEMBER_ADD_BODY),
    )
    .await;
    assert_eq!(bulk.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bulk_body = to_bytes(bulk.into_body(), usize::MAX).await.unwrap();
    assert!(
        std::str::from_utf8(&bulk_body)
            .unwrap()
            .contains("DB not connected")
    );
    let read = permissions_list(
        State(Arc::clone(&state)),
        Uri::from_static("/team/permissions_list?team_id=t1"),
        None,
        Some(Extension(auth.clone())),
    )
    .await;
    assert_eq!(read.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let read_body = to_bytes(read.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*read_body, br#"{"detail":{"error":"No db connected"}}"#);
    let update = permissions_update(
        State(Arc::clone(&state)),
        None,
        Some(Extension(auth.clone())),
        Bytes::from_static(PERMISSION_UPDATE_BODY),
    )
    .await;
    assert_eq!(update.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let update_body = to_bytes(update.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*update_body, br#"{"detail":{"error":"No db connected"}}"#);
    let bulk_update = permissions_bulk_update(
        State(Arc::clone(&state)),
        None,
        Some(Extension(auth)),
        Bytes::from_static(BULK_PERMISSION_BODY),
    )
    .await;
    assert_eq!(bulk_update.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bulk_update_body = to_bytes(bulk_update.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*bulk_update_body,
        br#"{"detail":{"error":"No db connected"}}"#
    );
}

#[tokio::test]
async fn permissions_list_requires_a_team_id() {
    let state = Arc::new(empty_state());
    let auth = actor_auth().unwrap();
    let response = permissions_list(
        State(state),
        Uri::from_static("/team/permissions_list"),
        None,
        Some(Extension(auth)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"detail":[{"type":"missing","loc":["query","team_id"],"msg":"Field required"}]}"#
    );
}

#[test]
fn team_id_query_reads_the_query_string() {
    assert_eq!(
        team_id_query(&Uri::from_static("/team/permissions_list?team_id=t1")),
        Some(String::from("t1"))
    );
    assert_eq!(
        team_id_query(&Uri::from_static(
            "/team/permissions_list?team_id=a&team_id=b"
        )),
        Some(String::from("b"))
    );
    assert_eq!(
        team_id_query(&Uri::from_static(
            "/team/permissions_list?other=o&team_id=t1"
        )),
        Some(String::from("t1"))
    );
    assert_eq!(
        team_id_query(&Uri::from_static("/team/permissions_list?other=o")),
        None
    );
    assert_eq!(
        team_id_query(&Uri::from_static("/team/permissions_list")),
        None
    );
}

#[tokio::test]
async fn body_request_decodes_and_rejects() {
    let request = body_request::<PermissionUpdateRequest>(
        br#"{"team_id":"t1","team_member_permissions":["/key/generate"]}"#,
    )
    .unwrap();
    assert_eq!(request.team_id, "t1");
    assert_eq!(
        request.team_member_permissions,
        vec![String::from("/key/generate")]
    );
    let response =
        body_request::<PermissionUpdateRequest>(br#"{"team_id":7,"team_member_permissions":[]}"#)
            .unwrap_err();
    let refused = *response;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refused_body = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
    assert!(
        std::str::from_utf8(&refused_body)
            .unwrap()
            .contains("team_id")
    );
}

#[tokio::test]
async fn respond_error_renders_each_envelope() {
    let detail = respond_error(&MemberWriteError::Detail {
        status: 403_u16,
        message: String::from("nope"),
    });
    assert_eq!(detail.status(), StatusCode::FORBIDDEN);
    let detail_body = to_bytes(detail.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*detail_body, br#"{"detail":{"error":"nope"}}"#);
    let text = respond_error(&MemberWriteError::Text {
        status: 422_u16,
        message: String::from("bad"),
    });
    assert_eq!(text.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let text_body = to_bytes(text.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*text_body, br#"{"detail":"bad"}"#);
    let internal = internal_error();
    assert_eq!(internal.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let internal_body = to_bytes(internal.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*internal_body,
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
    let missing = missing_query();
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let missing_body = to_bytes(missing.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*missing_body,
        br#"{"detail":[{"type":"missing","loc":["query","team_id"],"msg":"Field required"}]}"#
    );
    let rejected = unprocessable("broken");
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let rejected_body = to_bytes(rejected.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*rejected_body, br#"{"detail":"broken"}"#);
}

#[tokio::test]
async fn managed_serializes_the_handler_payload() {
    let auth = actor_auth().unwrap();
    let response = managed("bulk_team_member_add", Some(&auth), &auth, async {
        Ok::<String, MemberWriteError>(String::from("payload"))
    })
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#""payload""#);
    let failed = managed("team_member_permissions", Some(&auth), &auth, async {
        Err::<String, MemberWriteError>(MemberWriteError::Detail {
            status: 418_u16,
            message: String::from("teapot"),
        })
    })
    .await;
    assert_eq!(failed.status(), StatusCode::IM_A_TEAPOT);
    let failed_body = to_bytes(failed.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*failed_body, br#"{"detail":{"error":"teapot"}}"#);
}

#[test]
fn management_call_carries_the_function_and_source() {
    let auth = actor_auth().unwrap();
    let call = management_call("bulk_team_member_add", Some(&auth));
    assert_eq!(call.function_name, "bulk_team_member_add");
    assert!(call.request_kwargs.is_empty());
    assert!(call.data.is_none());
    assert!(call.user_api_key_dict.is_some());
    assert!(call.parent_otel_span.is_none());
    assert!(call.http_request.is_none());
    let bare = management_call("team_member_permissions", None);
    assert_eq!(bare.function_name, "team_member_permissions");
    assert!(bare.user_api_key_dict.is_none());
}

#[test]
fn team_permissions_copies_the_state() {
    let state = BulkState {
        lookup: None,
        tables: None,
        member_add: None,
        access: None,
        available_teams: AvailableTeams::Configured(vec![String::from("team-a")]),
    };
    let service = team_permissions(&state);
    assert_eq!(
        *service.available_teams,
        AvailableTeams::Configured(vec![String::from("team-a")])
    );
    assert!(service.lookup.is_none());
    assert!(service.tables.is_none());
    assert!(service.access.is_none());
}

#[test]
fn source_key_of_prefers_the_caller_context() {
    let caller = master_caller();
    let caller_key = caller
        .principal
        .source_key
        .0
        .clone()
        .expect("the master key source");
    let token = actor_auth().unwrap();
    let token_text = serde_json::to_string(&token).unwrap();
    let found = source_key_of(Some(Extension(caller)), Some(Extension(token)))
        .expect("a caller context is a source key");
    let key = found.0.expect("the caller's key");
    assert_eq!(
        serde_json::to_string(&key).unwrap(),
        serde_json::to_string(&caller_key).unwrap()
    );
    assert_ne!(serde_json::to_string(&key).unwrap(), token_text);
    let from_token = source_key_of(None, Some(Extension(actor_auth().unwrap())))
        .expect("a resolved token is a source key");
    assert!(from_token.0.is_some());
    assert!(source_key_of(None, None).is_none());
}

#[test]
fn inner_message_reads_the_route_envelopes() {
    assert_eq!(inner_message(br#"{"detail":{"error":"boom"}}"#), "boom");
    assert_eq!(inner_message(br#"{"detail":"text"}"#), "text");
    assert_eq!(
        inner_message(br#"{"error":{"message":"wrapped"}}"#),
        "wrapped"
    );
    assert_eq!(inner_message(br#"{"detail":{"message":"note"}}"#), "note");
    assert_eq!(inner_message(b"plain"), "plain");
    assert_eq!(inner_message(b""), "");
}

#[test]
fn message_of_reads_detail_and_error_objects() {
    let detail_error: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"detail":{"error":"boom"}}"#).unwrap();
    assert_eq!(message_of(&detail_error), Some(String::from("boom")));
    let detail_note: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"detail":{"message":"note"}}"#).unwrap();
    assert_eq!(message_of(&detail_note), Some(String::from("note")));
    let string_detail: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"detail":"flat"}"#).unwrap();
    assert_eq!(message_of(&string_detail), Some(String::from("flat")));
    let wrapped: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"error":{"message":"outer"}}"#).unwrap();
    assert_eq!(message_of(&wrapped), Some(String::from("outer")));
    let number_detail: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"detail":7}"#).unwrap();
    assert_eq!(message_of(&number_detail), None);
    let empty: BTreeMap<String, JsonData> = BTreeMap::new();
    assert_eq!(message_of(&empty), None);
}

#[test]
fn text_of_reads_only_strings() {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"name":"value","nested":{"name":"inner"},"number":3,"nothing":null}"#,
    )
    .unwrap();
    assert_eq!(text_of(&fields, "name"), Some(String::from("value")));
    assert_eq!(text_of(&fields, "nested"), None);
    assert_eq!(text_of(&fields, "number"), None);
    assert_eq!(text_of(&fields, "nothing"), None);
    assert_eq!(text_of(&fields, "absent"), None);
}

#[test]
fn rows_keeps_the_objects_of_the_array() {
    let document: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"updated_users":[{"user_id":"u1"},"text",3,{"user_id":"u2"}],"flat":[],"scalar":"text"}"#,
    )
    .unwrap();
    let users = rows(&document, "updated_users");
    assert_eq!(users.len(), 2);
    assert_eq!(text_of(&users[0], "user_id"), Some(String::from("u1")));
    assert_eq!(text_of(&users[1], "user_id"), Some(String::from("u2")));
    assert!(rows(&document, "flat").is_empty());
    assert!(rows(&document, "scalar").is_empty());
    assert!(rows(&document, "absent").is_empty());
}

#[tokio::test]
async fn all_users_without_a_pool_is_a_database_error() {
    let call = MemberAddCall {
        store: Arc::new(PostgresStore { pool: None }),
        router: Router::new(),
    };
    match call.all_users().await {
        Ok(users) => panic!("a pool-less store listed {} users", users.len()),
        Err(error) => assert_eq!(error.status(), 500),
    }
}

#[tokio::test]
async fn add_reads_the_delegated_route() {
    let call = MemberAddCall {
        store: Arc::new(PostgresStore { pool: None }),
        router: Router::new().route("/team/member_add", post(member_add_success)),
    };
    let request: TeamMemberAddRequest =
        serde_json::from_str(r#"{"team_id":"t1","member":{"user_id":"u1","role":"user"}}"#)
            .unwrap();
    let added = call.add(&request, &actor_auth().unwrap()).await.unwrap();
    assert_eq!(added.updated_users.len(), 1);
    assert_eq!(
        text_of(&added.updated_users[0], "user_id"),
        Some(String::from("u1"))
    );
    assert_eq!(added.updated_team_memberships.len(), 1);
    assert!(added.updated_team.contains_key("team_id"));
}

#[tokio::test]
async fn add_maps_a_delegated_error_envelope() {
    let call = MemberAddCall {
        store: Arc::new(PostgresStore { pool: None }),
        router: Router::new().route("/team/member_add", post(member_add_failure)),
    };
    let request: TeamMemberAddRequest =
        serde_json::from_str(r#"{"team_id":"t1","member":{"user_id":"u1","role":"user"}}"#)
            .unwrap();
    match call.add(&request, &actor_auth().unwrap()).await {
        Ok(_added) => panic!("the failed route cannot succeed"),
        Err(error) => {
            assert_eq!(error.status(), 404);
            assert_eq!(error.to_string(), "team gone");
        }
    }
}

#[tokio::test]
async fn all_users_lists_the_newest_first() {
    let url = Environment::parse_from(["team-member-bulk-route-tests"])
        .url
        .map(SecretString::from);
    let mut task =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()]);
    let fixture = task.resolve().await.unwrap();
    let config: Config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
    {
        let client = pool.get().await.unwrap();
        client
            .batch_execute(
                r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "created_at")
                VALUES ('older', 'older@example.com', '2024-01-01 00:00:00'),
                       ('newer', 'newer@example.com', '2024-06-01 00:00:00')"#,
            )
            .await
            .unwrap();
    }
    let call = MemberAddCall {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
        router: Router::new(),
    };
    let users = call.all_users().await.unwrap();
    assert_eq!(
        users,
        vec![
            UserIdentity {
                user_id: String::from("newer"),
                user_email: Some(String::from("newer@example.com")),
            },
            UserIdentity {
                user_id: String::from("older"),
                user_email: Some(String::from("older@example.com")),
            },
        ]
    );
    pool.close();
    fixture.close_async().await.unwrap();
}
