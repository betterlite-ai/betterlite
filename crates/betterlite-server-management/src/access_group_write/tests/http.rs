#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;

use super::support::{
    NameFailure, NameStore, admin, agent_row, call, field, fixture, group_row, items, key_row,
    member, snapshot, team_row, text_of, texts, write_state,
};
use crate::access_group_write::fixtures::database::FakeDatabase;
use crate::access_group_write::fixtures::state::{
    CREATED_AT, FakeScript, FakeState, NEW_GROUP_ID, PostCommitStep, UPDATED_AT, seeded_agent,
    seeded_group, seeded_key, seeded_team,
};

const CREATE_PATH: &str = "/v1/access_group";
const UNIFIED_CREATE_PATH: &str = "/v1/unified_access_group";

fn member_uri(access_group_id: &str) -> String {
    format!("{CREATE_PATH}/{access_group_id}")
}

fn unified_member_uri(access_group_id: &str) -> String {
    format!("{UNIFIED_CREATE_PATH}/{access_group_id}")
}

fn internal_envelope() -> Json {
    fixture(r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#)
}

fn delete_failure_detail() -> Json {
    fixture(r#"{"detail":"Failed to delete access group. Please try again."}"#)
}

fn still_carries(row: &Json, field_name: &str, access_group_id: &str) -> bool {
    texts(field(row, field_name)).contains(&access_group_id)
}

fn assert_create_defaults(response: &Json) {
    assert_eq!(text_of(field(response, "access_group_id")), NEW_GROUP_ID);
    assert_eq!(field(response, "description"), &Json::Null);
    assert_eq!(
        field(response, "access_model_names"),
        &Json::List(Vec::new())
    );
    assert_eq!(
        field(response, "access_mcp_server_ids"),
        &Json::List(Vec::new())
    );
    assert_eq!(field(response, "access_agent_ids"), &Json::List(Vec::new()));
    assert_eq!(
        field(response, "assigned_team_ids"),
        &Json::List(Vec::new())
    );
    assert_eq!(field(response, "assigned_key_ids"), &Json::List(Vec::new()));
    assert_eq!(text_of(field(response, "created_by")), "caller");
    assert_eq!(text_of(field(response, "updated_by")), "caller");
    assert_eq!(text_of(field(response, "created_at")), CREATED_AT);
    assert_eq!(text_of(field(response, "updated_at")), CREATED_AT);
}

#[tokio::test]
async fn create_null_defaults_and_actor() {
    let database = FakeDatabase::new(FakeState::default());
    let state = write_state(Some(database.clone()), NameStore::default());
    let body = r#"{"access_group_name":"math","description":null,"access_model_names":null,"access_mcp_server_ids":null,"access_agent_ids":null,"assigned_team_ids":null,"assigned_key_ids":null}"#;
    let (status, response) = call(state, "POST", CREATE_PATH, Some(&admin()), body).await;
    assert_eq!(status, 201);
    assert_create_defaults(&response);
    let stored = snapshot(&database);
    let row = group_row(&stored, NEW_GROUP_ID);
    assert_eq!(field(row, "description"), &Json::Null);
    assert_eq!(field(row, "access_model_names"), &Json::List(Vec::new()));
    assert_eq!(text_of(field(row, "created_by")), "caller");
    assert_eq!(text_of(field(row, "updated_by")), "caller");
    assert_eq!(
        database.journal(),
        vec!["cache_group", "team_caches:add", "key_caches:add"]
    );
}

#[tokio::test]
async fn duplicate_name_409() {
    let database = FakeDatabase::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: Vec::new(),
        keys: Vec::new(),
        agents: Vec::new(),
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "POST",
        CREATE_PATH,
        Some(&admin()),
        r#"{"access_group_name":"math"}"#,
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        response,
        fixture(r#"{"detail":"Access group 'math' already exists"}"#)
    );
    let stored = snapshot(&database);
    assert_eq!(items(field(&stored, "groups")).len(), 1);
    assert!(database.journal().is_empty());
}

#[tokio::test]
async fn rename_moves_the_stored_name() {
    let database = FakeDatabase::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: Vec::new(),
        keys: Vec::new(),
        agents: Vec::new(),
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "PUT",
        &member_uri("g1"),
        Some(&admin()),
        r#"{"access_group_name":"physics"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(text_of(field(&response, "access_group_name")), "physics");
    let stored = snapshot(&database);
    assert_eq!(
        text_of(field(group_row(&stored, "g1"), "access_group_name")),
        "physics"
    );
}

#[tokio::test]
async fn malformed_update_body_answers_422() {
    let database = FakeDatabase::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: Vec::new(),
        keys: Vec::new(),
        agents: Vec::new(),
    });
    let state = write_state(Some(database), NameStore::default());
    let (status, _) = call(
        state,
        "PUT",
        &member_uri("g1"),
        Some(&admin()),
        r#"{"description":5}"#,
    )
    .await;
    assert_eq!(status, 422);
}

#[tokio::test]
async fn unknown_team_rolls_back() {
    let database = FakeDatabase::new(FakeState {
        teams: vec![seeded_team("t1", Some("One"), &[])],
        groups: Vec::new(),
        keys: Vec::new(),
        agents: Vec::new(),
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "POST",
        CREATE_PATH,
        Some(&admin()),
        r#"{"access_group_name":"math","assigned_team_ids":["zzz","t1","aaa"]}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        response,
        fixture(r#"{"detail":"Unknown team ids: aaa, zzz"}"#)
    );
    let stored = snapshot(&database);
    assert!(items(field(&stored, "groups")).is_empty());
    assert_eq!(
        field(team_row(&stored, "t1"), "access_group_ids"),
        &fixture("[]")
    );
    assert!(database.journal().is_empty());
}

#[tokio::test]
async fn unknown_key_retained() {
    let database = FakeDatabase::new(FakeState {
        keys: vec![seeded_key("k1", &[])],
        groups: Vec::new(),
        teams: Vec::new(),
        agents: Vec::new(),
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "POST",
        CREATE_PATH,
        Some(&admin()),
        r#"{"access_group_name":"math","assigned_key_ids":["ghost","k1"]}"#,
    )
    .await;
    assert_eq!(status, 201);
    assert_eq!(
        texts(field(&response, "assigned_key_ids")),
        vec!["ghost", "k1"]
    );
    let stored = snapshot(&database);
    assert_eq!(
        texts(field(key_row(&stored, "k1"), "access_group_ids")),
        vec![NEW_GROUP_ID]
    );
    assert_eq!(
        texts(field(group_row(&stored, NEW_GROUP_ID), "assigned_key_ids")),
        vec!["ghost", "k1"]
    );
}

#[tokio::test]
async fn create_commit_cache_response_order() {
    let database = FakeDatabase::new(FakeState::default());
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, _) = call(
        state,
        "POST",
        CREATE_PATH,
        Some(&admin()),
        r#"{"access_group_name":"math"}"#,
    )
    .await;
    assert_eq!(status, 201);
    assert_eq!(
        database.journal(),
        vec!["cache_group", "team_caches:add", "key_caches:add"]
    );
}

#[tokio::test]
async fn post_commit_cache_failure_keeps_the_committed_row() {
    let script = FakeScript {
        fail_post_commit: Some(PostCommitStep::CacheGroup),
        fail_create_with: None,
        fail_update_with: None,
    };
    let database = FakeDatabase::with_script(
        FakeState {
            teams: vec![seeded_team("t1", Some("One"), &[])],
            keys: vec![seeded_key("k1", &[])],
            groups: Vec::new(),
            agents: Vec::new(),
        },
        script,
    );
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "POST",
        CREATE_PATH,
        Some(&admin()),
        r#"{"access_group_name":"math","assigned_team_ids":["t1"],"assigned_key_ids":["k1"]}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(response, internal_envelope());
    let stored = snapshot(&database);
    group_row(&stored, NEW_GROUP_ID);
    assert_eq!(
        texts(field(team_row(&stored, "t1"), "access_group_ids")),
        vec![NEW_GROUP_ID]
    );
    assert_eq!(
        texts(field(key_row(&stored, "k1"), "access_group_ids")),
        vec![NEW_GROUP_ID]
    );
    assert_eq!(database.journal(), vec!["cache_group"]);
}

#[tokio::test]
async fn post_commit_response_failure() {
    let database = FakeDatabase::new(FakeState {
        keys: vec![seeded_key("k1", &[])],
        groups: Vec::new(),
        teams: Vec::new(),
        agents: Vec::new(),
    });
    let names = NameStore {
        failure: NameFailure::Keys,
        mcp: BTreeMap::new(),
        agents: BTreeMap::new(),
        keys: BTreeMap::new(),
    };
    let state = write_state(Some(database.clone()), names);
    let (status, response) = call(
        state,
        "POST",
        CREATE_PATH,
        Some(&admin()),
        r#"{"access_group_name":"math","assigned_key_ids":["k1"]}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(response, internal_envelope());
    let stored = snapshot(&database);
    group_row(&stored, NEW_GROUP_ID);
    assert_eq!(
        database.journal(),
        vec!["cache_group", "team_caches:add", "key_caches:add"]
    );
}

fn assert_update_fields(response: &Json) {
    assert_eq!(text_of(field(response, "access_group_name")), "math");
    assert_eq!(field(response, "description"), &Json::Null);
    assert_eq!(
        field(response, "access_model_names"),
        &Json::List(Vec::new())
    );
    assert_eq!(
        field(response, "access_mcp_server_ids"),
        &Json::List(Vec::new())
    );
    assert_eq!(
        field(response, "assigned_team_ids"),
        &Json::List(Vec::new())
    );
    assert_eq!(texts(field(response, "assigned_key_ids")), vec!["k1"]);
    assert_eq!(text_of(field(response, "updated_by")), "caller");
    assert_eq!(text_of(field(response, "created_at")), CREATED_AT);
    assert_eq!(text_of(field(response, "updated_at")), UPDATED_AT);
}

fn assert_update_stored(stored: &Json) {
    let row = group_row(stored, "g1");
    assert_eq!(field(row, "description"), &Json::Null);
    assert_eq!(field(row, "access_model_names"), &Json::List(Vec::new()));
    assert_eq!(field(row, "assigned_team_ids"), &Json::List(Vec::new()));
    assert_eq!(texts(field(row, "assigned_key_ids")), vec!["k1"]);
    assert_eq!(
        field(team_row(stored, "t1"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        texts(field(key_row(stored, "k1"), "access_group_ids")),
        vec!["g1"]
    );
}

#[tokio::test]
async fn update_absent_null_and_empty() {
    let mut existing = seeded_group("g1", "math");
    existing.description = Some("old".to_owned());
    existing.access_model_names = Some(vec!["model-a".to_owned()]);
    existing.assigned_team_ids = Some(vec!["t1".to_owned()]);
    existing.assigned_key_ids = Some(vec!["k1".to_owned()]);
    let database = FakeDatabase::new(FakeState {
        groups: vec![existing],
        teams: vec![seeded_team("t1", Some("One"), &["g1"])],
        keys: vec![seeded_key("k1", &["g1"])],
        agents: Vec::new(),
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "PUT",
        &member_uri("g1"),
        Some(&admin()),
        r#"{"description":null,"access_model_names":[],"assigned_team_ids":null}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_update_fields(&response);
    assert_update_stored(&snapshot(&database));
    assert_eq!(
        database.journal(),
        vec![
            "cache_group",
            "team_caches:add",
            "team_caches:remove",
            "key_caches:add",
            "key_caches:remove",
        ]
    );
}

fn assert_update_membership(stored: &Json) {
    assert!(still_carries(
        team_row(stored, "t1"),
        "access_group_ids",
        "g1"
    ));
    assert!(!still_carries(
        team_row(stored, "t2"),
        "access_group_ids",
        "g1"
    ));
    assert!(still_carries(
        team_row(stored, "t3"),
        "access_group_ids",
        "g1"
    ));
    assert!(!still_carries(
        key_row(stored, "k1"),
        "access_group_ids",
        "g1"
    ));
    assert!(still_carries(
        key_row(stored, "k2"),
        "access_group_ids",
        "g1"
    ));
}

async fn assert_update_effects(initial: FakeState) {
    let database = FakeDatabase::new(initial);
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, _) = call(
        state,
        "PUT",
        &member_uri("g1"),
        Some(&admin()),
        r#"{"assigned_team_ids":["t1","t3"],"assigned_key_ids":["k2"]}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        database.journal(),
        vec![
            "cache_group",
            "team_caches:add",
            "team_caches:remove",
            "key_caches:add",
            "key_caches:remove",
        ]
    );
    assert_update_membership(&snapshot(&database));
}

async fn assert_update_post_commit_failure(initial: FakeState) {
    let script = FakeScript {
        fail_post_commit: Some(PostCommitStep::TeamsRemove),
        fail_create_with: None,
        fail_update_with: None,
    };
    let failing = FakeDatabase::with_script(initial, script);
    let state = write_state(Some(failing.clone()), NameStore::default());
    let (status, response) = call(
        state,
        "PUT",
        &member_uri("g1"),
        Some(&admin()),
        r#"{"description":"changed","assigned_team_ids":["t1","t3"],"assigned_key_ids":["k2"]}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(response, internal_envelope());
    assert_eq!(
        failing.journal(),
        vec!["cache_group", "team_caches:add", "team_caches:remove"]
    );
    let stored = snapshot(&failing);
    assert_eq!(
        text_of(field(group_row(&stored, "g1"), "description")),
        "changed"
    );
    assert!(still_carries(
        team_row(&stored, "t3"),
        "access_group_ids",
        "g1"
    ));
    assert!(!still_carries(
        team_row(&stored, "t2"),
        "access_group_ids",
        "g1"
    ));
}

#[tokio::test]
async fn update_effect_order() {
    let mut existing = seeded_group("g1", "math");
    existing.assigned_team_ids = Some(vec!["t1".to_owned(), "t2".to_owned()]);
    existing.assigned_key_ids = Some(vec!["k1".to_owned()]);
    let state_of = || FakeState {
        groups: vec![existing.clone()],
        teams: vec![
            seeded_team("t1", Some("One"), &["g1"]),
            seeded_team("t2", Some("Two"), &["g1"]),
            seeded_team("t3", Some("Three"), &[]),
        ],
        keys: vec![seeded_key("k1", &["g1"]), seeded_key("k2", &[])],
        agents: Vec::new(),
    };
    assert_update_effects(state_of()).await;
    assert_update_post_commit_failure(state_of()).await;
}

fn unique_conflict_script() -> FakeScript {
    FakeScript {
        fail_create_with: Some(
            "Unique constraint failed on the fields: (`access_group_name`)".to_owned(),
        ),
        fail_update_with: Some("P2002".to_owned()),
        fail_post_commit: None,
    }
}

async fn call_with_script(
    script: FakeScript,
    initial: FakeState,
    method: &str,
    uri: &str,
    body: &str,
) -> (u16, Json, FakeDatabase) {
    let database = FakeDatabase::with_script(initial, script);
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, response) = call(state, method, uri, Some(&admin()), body).await;
    (status, response, database)
}

fn assert_duplicate(status: u16, response: &Json, access_group_name: &str) {
    assert_eq!(status, 409);
    assert_eq!(
        response,
        &fixture(&format!(
            r#"{{"detail":"Access group '{access_group_name}' already exists"}}"#
        ))
    );
}

#[tokio::test]
async fn unique_race_mapping() {
    let script = unique_conflict_script();
    let (create_status, create_response, database) = call_with_script(
        script.clone(),
        FakeState::default(),
        "POST",
        CREATE_PATH,
        r#"{"access_group_name":"math"}"#,
    )
    .await;
    assert_duplicate(create_status, &create_response, "math");
    assert!(items(field(&snapshot(&database), "groups")).is_empty());

    let initial = FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: Vec::new(),
        keys: Vec::new(),
        agents: Vec::new(),
    };
    let (rename_status, rename_response, _) = call_with_script(
        script.clone(),
        initial.clone(),
        "PUT",
        &member_uri("g1"),
        r#"{"access_group_name":"taken","description":"x"}"#,
    )
    .await;
    assert_duplicate(rename_status, &rename_response, "taken");

    let (unnamed_status, unnamed_response, _) = call_with_script(
        script,
        initial,
        "PUT",
        &member_uri("g1"),
        r#"{"description":"x"}"#,
    )
    .await;
    assert_duplicate(unnamed_status, &unnamed_response, "");
}

fn assert_delete_effects(stored: &Json) {
    assert!(items(field(stored, "groups")).is_empty());
    assert_eq!(
        field(team_row(stored, "t1"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        field(team_row(stored, "t2"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        field(key_row(stored, "k1"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        field(key_row(stored, "k2"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        field(agent_row(stored, "a1"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        texts(field(team_row(stored, "t9"), "access_group_ids")),
        vec!["other"]
    );
    assert_eq!(
        texts(field(key_row(stored, "k9"), "access_group_ids")),
        vec!["other"]
    );
}

#[tokio::test]
async fn delete_drifted_both_sides() {
    let mut existing = seeded_group("g1", "math");
    existing.assigned_team_ids = Some(vec!["ghost".to_owned(), "t1".to_owned()]);
    existing.assigned_key_ids = Some(vec!["kghost".to_owned(), "k1".to_owned()]);
    let database = FakeDatabase::new(FakeState {
        groups: vec![existing],
        teams: vec![
            seeded_team("t1", Some("One"), &["g1"]),
            seeded_team("t2", Some("Two"), &["g1"]),
            seeded_team("t9", Some("Nine"), &["g1", "other"]),
        ],
        keys: vec![
            seeded_key("k1", &["g1"]),
            seeded_key("k2", &["g1"]),
            seeded_key("k9", &["g1", "other"]),
        ],
        agents: vec![seeded_agent("a1", &["g1"])],
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, body) = call(state, "DELETE", &member_uri("g1"), Some(&admin()), "").await;
    assert_eq!(status, 204);
    assert_eq!(body, Json::Null);
    assert_delete_effects(&snapshot(&database));
    assert_eq!(
        database.journal(),
        vec![
            "invalidate_group",
            "registry_detach",
            "team_caches:remove",
            "key_caches:remove",
        ]
    );
}

#[tokio::test]
async fn delete_agent_then_group() {
    let database = FakeDatabase::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        agents: vec![seeded_agent("a1", &["g1"]), seeded_agent("a2", &["other"])],
        teams: Vec::new(),
        keys: Vec::new(),
    });
    let state = write_state(Some(database.clone()), NameStore::default());
    let (status, _) = call(state, "DELETE", &member_uri("g1"), Some(&admin()), "").await;
    assert_eq!(status, 204);
    let stored = snapshot(&database);
    assert!(items(field(&stored, "groups")).is_empty());
    assert_eq!(
        field(agent_row(&stored, "a1"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        texts(field(agent_row(&stored, "a2"), "access_group_ids")),
        vec!["other"]
    );
    let journal = database.journal();
    assert_eq!(
        journal,
        vec![
            "invalidate_group",
            "registry_detach",
            "team_caches:remove",
            "key_caches:remove",
        ]
    );
}

async fn assert_delete_registry_failure(initial: FakeState) {
    let script = FakeScript {
        fail_post_commit: Some(PostCommitStep::Registry),
        fail_create_with: None,
        fail_update_with: None,
    };
    let failing = FakeDatabase::with_script(initial, script);
    let state = write_state(Some(failing.clone()), NameStore::default());
    let (status, response) = call(state, "DELETE", &member_uri("g1"), Some(&admin()), "").await;
    assert_eq!(status, 500);
    assert_eq!(response, delete_failure_detail());
    assert_eq!(
        failing.journal(),
        vec!["invalidate_group", "registry_detach"]
    );
    let stored = snapshot(&failing);
    assert!(items(field(&stored, "groups")).is_empty());
    assert_eq!(
        field(team_row(&stored, "t1"), "access_group_ids"),
        &fixture("[]")
    );
    assert_eq!(
        field(key_row(&stored, "k1"), "access_group_ids"),
        &fixture("[]")
    );
}

#[tokio::test]
async fn delete_post_commit_effect_order() {
    let state_of = || FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: vec![seeded_team("t1", Some("One"), &["g1"])],
        keys: vec![seeded_key("k1", &["g1"])],
        agents: Vec::new(),
    };
    let database = FakeDatabase::new(state_of());
    let state = write_state(Some(database.clone()), NameStore::default());
    let (delete_status, _) = call(state, "DELETE", &member_uri("g1"), Some(&admin()), "").await;
    assert_eq!(delete_status, 204);
    assert_eq!(
        database.journal(),
        vec![
            "invalidate_group",
            "registry_detach",
            "team_caches:remove",
            "key_caches:remove",
        ]
    );
    assert_delete_registry_failure(state_of()).await;
}

#[tokio::test]
async fn write_roles_and_db_order() {
    let body = r#"{"access_group_name":"math"}"#;
    let missing_database = write_state(None, NameStore::default());
    let (anonymous_status, anonymous_body) = call(
        Arc::clone(&missing_database),
        "POST",
        CREATE_PATH,
        None,
        body,
    )
    .await;
    assert_eq!(anonymous_status, 500);
    assert_eq!(
        anonymous_body,
        Json::Text("Internal Server Error".to_owned())
    );

    let (member_status, member_body) = call(
        Arc::clone(&missing_database),
        "POST",
        CREATE_PATH,
        Some(&member()),
        body,
    )
    .await;
    assert_eq!(member_status, 403);
    assert_eq!(
        field(field(&member_body, "detail"), "error"),
        &Json::Text(CommonProxyErrors::NotAllowedAccess.as_str().to_owned())
    );

    let (admin_status, admin_body) =
        call(missing_database, "POST", CREATE_PATH, Some(&admin()), body).await;
    assert_eq!(admin_status, 500);
    assert_eq!(
        field(field(&admin_body, "detail"), "error"),
        &Json::Text(CommonProxyErrors::DbNotConnectedError.as_str().to_owned())
    );

    let database = FakeDatabase::new(FakeState::default());
    let state = write_state(Some(database), NameStore::default());
    let (created_status, _) = call(state, "POST", CREATE_PATH, Some(&admin()), body).await;
    assert_eq!(created_status, 201);
}

async fn assert_write_cycle(create_path: &str, member_path: &str, name: &str) {
    let database = FakeDatabase::new(FakeState::default());
    let state = write_state(Some(database), NameStore::default());
    let create_body = format!(r#"{{"access_group_name":"{name}"}}"#);
    let (create_status, _) = call(
        Arc::clone(&state),
        "POST",
        create_path,
        Some(&admin()),
        &create_body,
    )
    .await;
    assert_eq!(create_status, 201);
    let (update_status, _) = call(
        Arc::clone(&state),
        "PUT",
        member_path,
        Some(&admin()),
        r#"{"description":"one"}"#,
    )
    .await;
    assert_eq!(update_status, 200);
    let (delete_status, body) = call(state, "DELETE", member_path, Some(&admin()), "").await;
    assert_eq!(delete_status, 204);
    assert_eq!(body, Json::Null);
}

#[tokio::test]
async fn unified_write_statuses() {
    assert_write_cycle(
        UNIFIED_CREATE_PATH,
        &unified_member_uri(NEW_GROUP_ID),
        "unified-one",
    )
    .await;
    assert_write_cycle(CREATE_PATH, &member_uri(NEW_GROUP_ID), "legacy-two").await;
}

#[tokio::test]
async fn missing_group_answers_404() {
    let database = FakeDatabase::new(FakeState::default());
    let state = write_state(Some(database), NameStore::default());
    let (update_status, update_body) = call(
        Arc::clone(&state),
        "PUT",
        &member_uri("missing"),
        Some(&admin()),
        r#"{"description":"x"}"#,
    )
    .await;
    assert_eq!(update_status, 404);
    assert_eq!(
        update_body,
        fixture(r#"{"detail":"Access group 'missing' not found"}"#)
    );
    let (delete_status, delete_body) =
        call(state, "DELETE", &member_uri("missing"), Some(&admin()), "").await;
    assert_eq!(delete_status, 404);
    assert_eq!(
        delete_body,
        fixture(r#"{"detail":"Access group 'missing' not found"}"#)
    );
}
