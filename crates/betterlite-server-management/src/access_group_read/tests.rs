#![cfg(test)]

mod name_concurrency;
mod postgres_read;
mod postgres_support;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::slice::from_ref;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::body::to_bytes;
use axum::response::IntoResponse as _;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use rstest::rstest;

use self::postgres_support::TestDatabase;
use self::support::{
    Counters, Failure, FakeDatabase, FakeNameStore, FakeTeamTable, ReadState, RecordingCache, call,
    caller, database, display_names, field, fixture, group, items, read_state, team, text_of,
};
use crate::access_group_read::cache::{cache_access_group_record, record_to_access_group_table};
use crate::access_group_read::database::{AccessGroupReadDatabase as _, PostgresAccessGroupRead};
use crate::access_group_read::error::AccessGroupReadError;
use crate::access_group_read::guard::require_proxy_admin;
use crate::access_group_read::names::{DisplayNames, GroupDisplayNames as _};
use crate::access_group_read::projection::{
    ResourceNames, attached_team_ids_by_group, record_to_response,
};
use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::{AccessGroupRecord, TeamRecord};
use crate::access_group_read::protocols::tables::TeamWhere;
use crate::access_group_read::responses::{attached_team_ids_for, responses_for};
use crate::access_group_read::teams::require_teams_exist;
use crate::access_group_read::types::{
    AccessGroupCreateRequest, AccessGroupResource, AccessGroupUpdateRequest,
};

const G1_BODY: &str = r#"{
    "access_group_id": "g1",
    "access_group_name": "name-g1",
    "description": null,
    "access_model_names": [],
    "access_mcp_server_ids": [],
    "access_agent_ids": [],
    "assigned_team_ids": [],
    "assigned_key_ids": [],
    "access_mcp_servers": [],
    "access_agents": [],
    "assigned_teams": [],
    "assigned_keys": [],
    "created_at": "2020-01-01T00:00:00",
    "created_by": null,
    "updated_at": "2020-01-01T00:00:00",
    "updated_by": null
}"#;

#[rstest]
#[case::admin_list("proxy_admin", "/v1/access_group", 200)]
#[case::admin_unified_list("proxy_admin", "/v1/unified_access_group", 200)]
#[case::admin_get("proxy_admin", "/v1/access_group/g1", 200)]
#[case::admin_unified_get("proxy_admin", "/v1/unified_access_group/g1", 200)]
#[case::viewer_list("proxy_admin_viewer", "/v1/access_group", 200)]
#[case::viewer_unified_list("proxy_admin_viewer", "/v1/unified_access_group", 200)]
#[case::viewer_get("proxy_admin_viewer", "/v1/access_group/g1", 200)]
#[case::viewer_unified_get("proxy_admin_viewer", "/v1/unified_access_group/g1", 200)]
#[case::user_list("internal_user", "/v1/access_group", 403)]
#[case::user_unified_list("internal_user", "/v1/unified_access_group", 403)]
#[case::user_get("internal_user", "/v1/access_group/g1", 403)]
#[case::user_unified_get("internal_user", "/v1/unified_access_group/g1", 403)]
#[tokio::test]
async fn viewer_and_admin_read(#[case] role: &str, #[case] uri: &str, #[case] expected: u16) {
    let state = read_state(
        Some(database(vec![group("g1")], Vec::new())),
        FakeNameStore::default(),
    );
    let (status, body) = call(state, uri, &caller(role)).await;
    assert_eq!(status, expected, "{role} {uri}");
    if expected == 403 {
        assert_eq!(
            field(field(&body, "detail"), "error"),
            &Json::Text(CommonProxyErrors::NotAllowedAccess.as_str().to_owned())
        );
    } else if uri.ends_with("/g1") {
        assert_eq!(text_of(field(&body, "access_group_id")), "g1");
    } else {
        assert_eq!(text_of(field(&items(&body)[0], "access_group_id")), "g1");
    }
}

#[rstest]
#[case::user_list("internal_user", "/v1/access_group", 403)]
#[case::user_unified_list("internal_user", "/v1/unified_access_group", 403)]
#[case::user_get("internal_user", "/v1/access_group/g1", 403)]
#[case::user_unified_get("internal_user", "/v1/unified_access_group/g1", 403)]
#[case::admin_list("proxy_admin", "/v1/access_group", 500)]
#[case::admin_unified_list("proxy_admin", "/v1/unified_access_group", 500)]
#[case::admin_get("proxy_admin", "/v1/access_group/g1", 500)]
#[case::admin_unified_get("proxy_admin", "/v1/unified_access_group/g1", 500)]
#[case::viewer_list("proxy_admin_viewer", "/v1/access_group", 500)]
#[case::viewer_unified_list("proxy_admin_viewer", "/v1/unified_access_group", 500)]
#[case::viewer_get("proxy_admin_viewer", "/v1/access_group/g1", 500)]
#[case::viewer_unified_get("proxy_admin_viewer", "/v1/unified_access_group/g1", 500)]
#[tokio::test]
async fn role_before_database(#[case] role: &str, #[case] uri: &str, #[case] expected: u16) {
    let state = read_state(None, FakeNameStore::default());
    let (status, body) = call(state, uri, &caller(role)).await;
    assert_eq!(status, expected, "{role} {uri}");
    let error = if expected == 403 {
        CommonProxyErrors::NotAllowedAccess
    } else {
        CommonProxyErrors::DbNotConnectedError
    };
    assert_eq!(
        field(field(&body, "detail"), "error"),
        &Json::Text(error.as_str().to_owned())
    );
}

#[tokio::test]
async fn list_order_and_empty() {
    let state = read_state(
        Some(database(vec![group("g2"), group("g1")], Vec::new())),
        FakeNameStore::default(),
    );
    let (status, body) = call(
        Arc::clone(&state),
        "/v1/access_group",
        &caller("proxy_admin"),
    )
    .await;
    assert_eq!(status, 200);
    let order: Vec<&str> = items(&body)
        .iter()
        .map(|row| text_of(field(row, "access_group_id")))
        .collect();
    assert_eq!(order, vec!["g2", "g1"]);
    let (alias_status, alias_body) = call(
        Arc::clone(&state),
        "/v1/unified_access_group",
        &caller("proxy_admin"),
    )
    .await;
    assert_eq!(alias_status, 200);
    assert_eq!(alias_body, body);

    let empty = read_state(Some(FakeDatabase::default()), FakeNameStore::default());
    let (empty_status, empty_body) = call(empty, "/v1/access_group", &caller("proxy_admin")).await;
    assert_eq!(empty_status, 200);
    assert_eq!(empty_body, Json::List(Vec::new()));
}

#[rstest]
#[case::plain("/v1/access_group/missing")]
#[case::unified("/v1/unified_access_group/missing")]
#[tokio::test]
async fn missing_group(#[case] missing: &str) {
    let state = read_state(
        Some(database(vec![group("g1")], Vec::new())),
        FakeNameStore::default(),
    );
    let (missing_status, missing_body) =
        call(Arc::clone(&state), missing, &caller("proxy_admin")).await;
    assert_eq!(missing_status, 404, "{missing}");
    assert_eq!(
        field(&missing_body, "detail"),
        &Json::Text("Access group 'missing' not found".to_owned())
    );
    let (found_status, found_body) = call(
        Arc::clone(&state),
        "/v1/access_group/g1",
        &caller("proxy_admin"),
    )
    .await;
    assert_eq!(found_status, 200);
    assert_eq!(found_body, fixture(G1_BODY));
    let (aliased_status, aliased) =
        call(state, "/v1/unified_access_group/g1", &caller("proxy_admin")).await;
    assert_eq!(aliased_status, 200);
    assert_eq!(aliased, found_body);
}

fn mirror_record() -> AccessGroupRecord {
    let mut stored = group("g1");
    stored.assigned_team_ids = Some(vec!["gone".to_owned(), "t2".to_owned()]);
    stored
}

fn mirror_teams() -> Vec<TeamRecord> {
    let carried = vec!["g1".to_owned()];
    vec![
        team("t1", Some("Team One"), Some(&carried)),
        team("t2", None, None),
    ]
}

#[tokio::test]
async fn team_mirror_projection() {
    let counters = Arc::new(Counters::default());
    let db = FakeDatabase {
        groups: vec![mirror_record()],
        teams: mirror_teams(),
        failure: Failure::None,
        counters: Arc::clone(&counters),
    };
    let state = read_state(Some(db), FakeNameStore::default());
    let (status, body) = call(state, "/v1/access_group/g1", &caller("proxy_admin")).await;
    assert_eq!(status, 200);
    assert_eq!(
        field(&body, "assigned_team_ids"),
        &fixture(r#"["t2", "t1"]"#)
    );
    assert_eq!(
        field(&body, "assigned_teams"),
        &fixture(r#"[{"id": "t2", "name": null}, {"id": "t1", "name": "Team One"}]"#)
    );
    assert_eq!(
        *counters.team_filter.lock().expect("team filter"),
        Some(TeamWhere::CarryingAnyOrIdIn {
            groups: vec!["g1".to_owned()],
            ids: vec!["gone".to_owned(), "t2".to_owned()],
        })
    );
}

fn carrying(team_id: &str) -> TeamRecord {
    TeamRecord {
        team_id: team_id.to_owned(),
        team_alias: None,
        access_group_ids: Some(vec!["g1".to_owned()]),
    }
}

fn listed(team_id: &str) -> TeamRecord {
    TeamRecord {
        team_id: team_id.to_owned(),
        team_alias: None,
        access_group_ids: Some(Vec::new()),
    }
}

#[rstest]
#[case::stored_then_carrying(
    vec!["t3", "t2"],
    vec![carrying("t1"), listed("t2"), carrying("t4"), listed("t3")],
    vec!["t3", "t2", "t1", "t4"]
)]
#[case::stored_duplicate_collapses(
    vec!["t2", "t2"],
    vec![listed("t2"), carrying("t2")],
    vec!["t2"]
)]
#[case::carrying_only(vec![], vec![carrying("t1")], vec!["t1"])]
#[tokio::test]
async fn stored_then_carrying_order(
    #[case] stored: Vec<&str>,
    #[case] teams: Vec<TeamRecord>,
    #[case] expected: Vec<&str>,
) {
    let mut record = group("g1");
    record.assigned_team_ids = Some(stored.iter().map(|id| (*id).to_owned()).collect());
    let db = database(vec![record], teams);
    let names = display_names(FakeNameStore::default());
    let responses = responses_for(&db, &names, &db.groups)
        .await
        .expect("the projection answers");
    let got: Vec<&str> = responses[0]
        .assigned_team_ids
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn another_records_team_is_not_attached() {
    let mut second = group("g2");
    second.assigned_team_ids = Some(vec!["t2".to_owned()]);
    let attached = attached_team_ids_by_group(&[group("g1"), second], &[listed("t2")]);
    assert_eq!(attached.get("g1"), Some(&Vec::<String>::new()));
    assert_eq!(attached.get("g2"), Some(&vec!["t2".to_owned()]));
}

#[tokio::test]
async fn empty_projection_no_io() {
    let counters = Arc::new(Counters::default());
    let db = FakeDatabase {
        groups: Vec::new(),
        teams: Vec::new(),
        failure: Failure::None,
        counters: Arc::clone(&counters),
    };
    let names = display_names(FakeNameStore {
        mcp: BTreeMap::new(),
        agents: BTreeMap::new(),
        keys: BTreeMap::new(),
        failure: Failure::None,
        counters: Arc::clone(&counters),
    });
    assert!(responses_for(&db, &names, &[]).await.unwrap().is_empty());
    assert!(attached_team_ids_for(&db, &[]).await.unwrap().is_empty());
    assert!(attached_team_ids_by_group(&[], &[]).is_empty());
    let calls: usize = [
        counters.list.load(Ordering::SeqCst),
        counters.find.load(Ordering::SeqCst),
        counters.teams.load(Ordering::SeqCst),
        counters.mcp.load(Ordering::SeqCst),
        counters.agents.load(Ordering::SeqCst),
        counters.keys.load(Ordering::SeqCst),
    ]
    .iter()
    .sum();
    assert_eq!(calls, 0);
}

#[tokio::test]
async fn attached_ids_for_queries_teams_once() {
    let db = database(vec![group("g1")], vec![carrying("t1")]);
    let attached = attached_team_ids_for(&db, &db.groups)
        .await
        .expect("the attached ids answer");
    assert_eq!(attached.get("g1"), Some(&vec!["t1".to_owned()]));
}

// The production router's empty registry: a config agent outside the store has no name to project
#[tokio::test]
async fn config_agents_have_no_name_without_a_registry() {
    let names = display_names(FakeNameStore::default());
    let labels = names
        .agent_names(&["config-agent".to_owned()])
        .await
        .expect("the empty batch answers");
    assert!(labels.is_empty());
}

fn resource(id: &str, name: Option<&str>) -> AccessGroupResource {
    AccessGroupResource {
        id: id.to_owned(),
        name: name.map(str::to_owned),
    }
}

fn labeled_store(counters: Arc<Counters>) -> FakeNameStore {
    FakeNameStore {
        mcp: BTreeMap::from([
            ("m1".to_owned(), "One".to_owned()),
            ("m2".to_owned(), "Two".to_owned()),
        ]),
        agents: BTreeMap::from([("a1".to_owned(), "Agent One".to_owned())]),
        keys: BTreeMap::from([("k1".to_owned(), "Key One".to_owned())]),
        failure: Failure::None,
        counters,
    }
}

fn labeled_groups() -> (Arc<Counters>, FakeDatabase, DisplayNames<FakeNameStore>) {
    let mut first = group("g1");
    first.access_mcp_server_ids = Some(vec!["m1".to_owned(), "m2".to_owned(), "m1".to_owned()]);
    first.access_agent_ids = Some(vec!["a2".to_owned(), "a1".to_owned()]);
    first.assigned_key_ids = Some(vec!["k2".to_owned(), "k1".to_owned()]);
    let mut second = group("g2");
    second.access_mcp_server_ids = Some(vec!["m2".to_owned(), "m3".to_owned()]);
    let counters = Arc::new(Counters::default());
    let db = FakeDatabase {
        groups: vec![first, second],
        teams: Vec::new(),
        failure: Failure::None,
        counters: Arc::clone(&counters),
    };
    let names = display_names(labeled_store(Arc::clone(&counters)));
    (counters, db, names)
}

#[tokio::test]
async fn label_batches_and_order() {
    let (counters, db, names) = labeled_groups();
    let responses = responses_for(&db, &names, &db.groups)
        .await
        .expect("the projection answers");
    assert_eq!(responses.len(), 2);
    assert_eq!(counters.teams.load(Ordering::SeqCst), 1);
    assert_eq!(counters.mcp.load(Ordering::SeqCst), 1);
    assert_eq!(counters.agents.load(Ordering::SeqCst), 1);
    assert_eq!(counters.keys.load(Ordering::SeqCst), 1);
    assert_eq!(
        *counters.mcp_ids.lock().expect("mcp ids"),
        vec!["m1".to_owned(), "m2".to_owned(), "m3".to_owned()]
    );
    assert_eq!(
        *counters.agent_ids.lock().expect("agent ids"),
        vec!["a1".to_owned(), "a2".to_owned()]
    );
    assert_eq!(
        *counters.key_ids.lock().expect("key ids"),
        vec!["k1".to_owned(), "k2".to_owned()]
    );
}

#[tokio::test]
async fn labels_keep_duplicates() {
    let (_, db, names) = labeled_groups();
    let responses = responses_for(&db, &names, &db.groups)
        .await
        .expect("the projection answers");
    assert_eq!(
        responses[0].access_mcp_servers,
        vec![
            resource("m1", Some("One")),
            resource("m2", Some("Two")),
            resource("m1", Some("One")),
        ]
    );
    assert_eq!(
        responses[1].access_mcp_servers,
        vec![resource("m2", Some("Two")), resource("m3", None)]
    );
    assert_eq!(
        responses[0].access_agents,
        vec![resource("a2", None), resource("a1", Some("Agent One"))]
    );
    assert_eq!(
        responses[0].assigned_keys,
        vec![resource("k2", None), resource("k1", Some("Key One"))]
    );
}

#[tokio::test]
async fn unknown_resource_null_label() {
    let mut record = group("g1");
    record.access_mcp_server_ids = Some(vec!["gone-mcp".to_owned()]);
    record.access_agent_ids = Some(vec!["gone-agent".to_owned()]);
    record.assigned_team_ids = Some(vec!["gone-team".to_owned()]);
    record.assigned_key_ids = Some(vec!["gone-key".to_owned()]);
    let state = read_state(
        Some(database(vec![record], Vec::new())),
        FakeNameStore::default(),
    );
    let (status, body) = call(state, "/v1/access_group/g1", &caller("proxy_admin")).await;
    assert_eq!(status, 200);
    assert_eq!(
        field(&body, "access_mcp_servers"),
        &fixture(r#"[{"id": "gone-mcp", "name": null}]"#)
    );
    assert_eq!(
        field(&body, "access_agents"),
        &fixture(r#"[{"id": "gone-agent", "name": null}]"#)
    );
    assert_eq!(field(&body, "assigned_teams"), &Json::List(Vec::new()));
    assert_eq!(field(&body, "assigned_team_ids"), &Json::List(Vec::new()));
    assert_eq!(
        field(&body, "assigned_keys"),
        &fixture(r#"[{"id": "gone-key", "name": null}]"#)
    );
    assert_eq!(
        field(&body, "access_mcp_server_ids"),
        &fixture(r#"["gone-mcp"]"#)
    );
}

fn key_hash_record() -> AccessGroupRecord {
    let mut record = group("g1");
    record.assigned_key_ids = Some(vec![
        "hash-a".to_owned(),
        "hash-b".to_owned(),
        "hash-a".to_owned(),
    ]);
    record
}

#[tokio::test]
async fn key_hash_and_alias_projection() {
    let counters = Arc::new(Counters::default());
    let db = FakeDatabase {
        groups: vec![key_hash_record()],
        teams: Vec::new(),
        failure: Failure::None,
        counters: Arc::clone(&counters),
    };
    let names = FakeNameStore {
        mcp: BTreeMap::new(),
        agents: BTreeMap::new(),
        keys: BTreeMap::from([("hash-a".to_owned(), "alias-a".to_owned())]),
        failure: Failure::None,
        counters: Arc::clone(&counters),
    };
    let state = read_state(Some(db), names);
    let (status, body) = call(state, "/v1/access_group/g1", &caller("proxy_admin")).await;
    assert_eq!(status, 200);
    assert_eq!(
        field(&body, "assigned_key_ids"),
        &fixture(r#"["hash-a", "hash-b", "hash-a"]"#)
    );
    assert_eq!(
        field(&body, "assigned_keys"),
        &fixture(
            r#"[{"id": "hash-a", "name": "alias-a"}, {"id": "hash-b", "name": null}, {"id": "hash-a", "name": "alias-a"}]"#
        )
    );
    assert_eq!(
        *counters.key_ids.lock().expect("key ids"),
        vec!["hash-a".to_owned(), "hash-b".to_owned()]
    );
}

#[rstest]
#[case::mcp(Failure::Mcp)]
#[case::agents(Failure::Agents)]
#[case::keys(Failure::Keys)]
#[tokio::test]
async fn enrichment_failure_propagates(#[case] failure: Failure) {
    let mut record = group("g1");
    match failure {
        Failure::Mcp => record.access_mcp_server_ids = Some(vec!["m1".to_owned()]),
        Failure::Agents => record.access_agent_ids = Some(vec!["a1".to_owned()]),
        Failure::Keys => record.assigned_key_ids = Some(vec!["k1".to_owned()]),
        Failure::None | Failure::List | Failure::Find | Failure::Teams => {
            panic!("the case names a display-name batch")
        }
    }
    let base = database(vec![record], Vec::new());
    let names = FakeNameStore {
        mcp: BTreeMap::new(),
        agents: BTreeMap::new(),
        keys: BTreeMap::new(),
        failure,
        counters: Arc::new(Counters::default()),
    };
    let error = responses_for(&base, &display_names(names), &base.groups)
        .await
        .expect_err("the failing enrichment is reported");
    assert!(matches!(error, AccessGroupReadError::Names(_)));
    let failing = FakeDatabase {
        failure: Failure::Teams,
        ..database(vec![group("g1")], Vec::new())
    };
    let team_error = responses_for(
        &failing,
        &display_names(FakeNameStore::default()),
        &failing.groups,
    )
    .await
    .expect_err("the failing team read is reported");
    assert!(matches!(team_error, AccessGroupReadError::Store(_)));
}

fn failing_database(failure: Failure) -> FakeDatabase {
    FakeDatabase {
        failure,
        ..database(Vec::new(), Vec::new())
    }
}

async fn fails_with_internal(state: ReadState, uri: &str) {
    let (status, body) = call(state, uri, &caller("proxy_admin")).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        fixture(
            r#"{"error": {"message": "Internal server error", "type": "internal_server_error"}}"#
        )
    );
}

#[tokio::test]
async fn database_failure_reaches_http() {
    let names = FakeNameStore {
        mcp: BTreeMap::new(),
        agents: BTreeMap::new(),
        keys: BTreeMap::new(),
        failure: Failure::Mcp,
        counters: Arc::new(Counters::default()),
    };
    let mut record = group("g1");
    record.access_mcp_server_ids = Some(vec!["m1".to_owned()]);
    let state = read_state(Some(database(vec![record], Vec::new())), names);
    fails_with_internal(state, "/v1/access_group").await;
    fails_with_internal(
        read_state(
            Some(failing_database(Failure::List)),
            FakeNameStore::default(),
        ),
        "/v1/access_group",
    )
    .await;
    fails_with_internal(
        read_state(
            Some(failing_database(Failure::Find)),
            FakeNameStore::default(),
        ),
        "/v1/access_group/g1",
    )
    .await;
}

fn json_text(text: &str) -> Json {
    serde_json::from_str(text).expect("the request body parses")
}

fn create_request_defaults() {
    let create: AccessGroupCreateRequest =
        serde_json::from_str(r#"{"access_group_name": "n"}"#).unwrap();
    assert_eq!(create.access_group_name, "n");
    assert_eq!(create.description, None);
    assert_eq!(create.access_model_names, None);
    assert_eq!(create.access_mcp_server_ids, None);
    assert_eq!(create.access_agent_ids, None);
    assert_eq!(create.assigned_team_ids, None);
    assert_eq!(create.assigned_key_ids, None);
    serde_json::from_str::<AccessGroupCreateRequest>("{}").expect_err("the name is required");
}

fn update_request_fields() {
    let defaults = AccessGroupUpdateRequest::from_value(&json_text("{}")).unwrap();
    assert!(defaults.fields_set.is_empty());
    assert_eq!(defaults.description, None);
    let explicit = AccessGroupUpdateRequest::from_value(&json_text(
        r#"{"description": null, "access_model_names": null, "unknown": 1}"#,
    ))
    .unwrap();
    assert_eq!(
        explicit.fields_set,
        BTreeSet::from(["description".to_owned(), "access_model_names".to_owned()])
    );
    assert_eq!(explicit.description, None);
    assert_eq!(explicit.access_model_names, None);
    let named =
        AccessGroupUpdateRequest::from_value(&json_text(r#"{"assigned_key_ids": ["k1", "k2"]}"#))
            .unwrap();
    assert_eq!(
        named.assigned_key_ids,
        Some(vec!["k1".to_owned(), "k2".to_owned()])
    );
    assert_eq!(
        named.fields_set,
        BTreeSet::from(["assigned_key_ids".to_owned()])
    );
    let described = AccessGroupUpdateRequest::from_value(&json_text(
        r#"{"access_group_name": "n", "description": "d"}"#,
    ))
    .unwrap();
    assert_eq!(described.access_group_name, Some("n".to_owned()));
    assert_eq!(described.description, Some("d".to_owned()));
}

#[test]
fn request_shape_defaults() {
    create_request_defaults();
    update_request_fields();
}

#[test]
fn request_shape_rejects_wrong_types() {
    let wrong = AccessGroupUpdateRequest::from_value(&json_text(r#"{"access_agent_ids": "no"}"#))
        .unwrap_err();
    assert_eq!(
        wrong.to_string(),
        "access_agent_ids: Input should be a valid list of strings"
    );
    let not_object = AccessGroupUpdateRequest::from_value(&json_text("[]")).unwrap_err();
    assert_eq!(
        not_object.to_string(),
        "the request body is not a JSON object"
    );
    let wrong_name =
        serde_json::from_str::<AccessGroupCreateRequest>(r#"{"access_group_name": 3}"#)
            .unwrap_err();
    assert!(
        wrong_name
            .to_string()
            .starts_with("invalid type: integer `3`, expected a string"),
        "{wrong_name}"
    );
}

#[rstest]
#[case::models("access_model_names")]
#[case::mcp("access_mcp_server_ids")]
#[case::agents("access_agent_ids")]
#[case::teams("assigned_team_ids")]
#[case::keys("assigned_key_ids")]
fn required_response_lists(#[case] name: &str) {
    let mut record = group("g1");
    match name {
        "access_model_names" => record.access_model_names = None,
        "access_mcp_server_ids" => record.access_mcp_server_ids = None,
        "access_agent_ids" => record.access_agent_ids = None,
        "assigned_team_ids" => record.assigned_team_ids = None,
        "assigned_key_ids" => record.assigned_key_ids = None,
        _ => panic!("the case names a list"),
    }
    let expected = format!("the stored access group row has no {name} list");
    let table = record_to_access_group_table(&record).expect_err("a null list has no table row");
    assert_eq!(table.to_string(), expected);
    if name == "assigned_team_ids" {
        let response = record_to_response(&record, &[], &ResourceNames::default())
            .expect("the stored team mirror is not read");
        assert!(response.assigned_team_ids.is_empty());
    } else {
        let response = record_to_response(&record, &[], &ResourceNames::default())
            .expect_err("a null stored list is not normalized");
        assert_eq!(response.to_string(), expected);
    }
}

#[rstest]
#[case::models("access_model_names")]
#[case::mcp("access_mcp_server_ids")]
#[case::agents("access_agent_ids")]
#[case::teams("assigned_team_ids")]
#[case::keys("assigned_key_ids")]
fn response_renders_every_list(#[case] list: &str) {
    let response = record_to_response(&group("g1"), &[], &ResourceNames::default())
        .expect("the fully typed row projects");
    let wire = fixture(&serde_json::to_string(&response).expect("the response renders"));
    assert_eq!(field(&wire, list), &Json::List(Vec::new()));
    assert_eq!(field(&wire, "description"), &Json::Null);
    assert_eq!(field(&wire, "created_by"), &Json::Null);
    assert_eq!(field(&wire, "updated_by"), &Json::Null);
    assert_eq!(
        field(&wire, "created_at"),
        &Json::Text("2020-01-01T00:00:00".to_owned())
    );
}

#[test]
fn resource_label_round_trips() {
    let label = serde_json::from_str::<AccessGroupResource>(r#"{"id": "x", "name": null}"#)
        .expect("the label reads");
    assert_eq!(
        label,
        AccessGroupResource {
            id: "x".to_owned(),
            name: None
        }
    );
    assert_eq!(
        serde_json::to_string(&label).expect("the label renders"),
        r#"{"id":"x","name":null}"#
    );
    let unnamed = serde_json::from_str::<AccessGroupResource>(r#"{"id": "x"}"#)
        .expect("the nullable name defaults");
    assert_eq!(unnamed.name, None);
    serde_json::from_str::<AccessGroupResource>(r#"{"name": "x"}"#)
        .expect_err("the id is required");
}

#[rstest]
#[case::viewer("proxy_admin_viewer")]
#[case::internal_user("internal_user")]
fn proxy_admin_only_guard(#[case] role: &str) {
    require_proxy_admin(&caller("proxy_admin").principal).expect("the admin passes");
    let error = require_proxy_admin(&caller(role).principal).expect_err("the role is refused");
    assert_eq!(
        error.to_string(),
        CommonProxyErrors::NotAllowedAccess.as_str()
    );
}

#[tokio::test]
async fn require_teams_sorted_missing() {
    let empty = FakeTeamTable::default();
    require_teams_exist(&empty, &[])
        .await
        .expect("an empty input needs no lookup");
    assert!(empty.filters.lock().expect("team filters").is_empty());

    let known = FakeTeamTable {
        teams: vec![team("a", None, None)],
        filters: Arc::new(Mutex::new(Vec::new())),
    };
    let error = require_teams_exist(
        &known,
        &[
            "d".to_owned(),
            "a".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
            "c".to_owned(),
        ],
    )
    .await
    .expect_err("the missing ids are reported");
    assert_eq!(error.to_string(), "Unknown team ids: c, d");
    assert_eq!(
        *known.filters.lock().expect("team filters"),
        vec![TeamWhere::IdIn(vec![
            "d".to_owned(),
            "a".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
            "c".to_owned(),
        ])]
    );
    require_teams_exist(&known, &["a".to_owned()])
        .await
        .expect("every requested team exists");
}

#[tokio::test]
async fn unknown_teams_is_a_bad_request() {
    let known = FakeTeamTable {
        teams: vec![team("a", None, None)],
        filters: Arc::new(Mutex::new(Vec::new())),
    };
    let error = require_teams_exist(&known, &["z".to_owned(), "a".to_owned()])
        .await
        .expect_err("the missing ids are reported");
    let response = error.into_response();
    assert_eq!(response.status().as_u16(), 400);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body = serde_json::from_slice::<Json>(&bytes).expect("the body is JSON");
    assert_eq!(
        field(&body, "detail"),
        &Json::Text("Unknown team ids: z".to_owned())
    );
}

#[tokio::test]
async fn require_teams_postgres_lookup() {
    let database = TestDatabase::start().await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" ("team_id") VALUES ($1), ($2)"#,
            &[&"t1", &"t2"],
        )
        .await;
    let client = database.pool.get().await.expect("a fixture connection");
    let tables = PgAccessGroupTables { client: &client };
    require_teams_exist(&tables, &["t1".to_owned()])
        .await
        .expect("a stored team exists");
    let error = require_teams_exist(
        &tables,
        &[
            "t3".to_owned(),
            "t1".to_owned(),
            "t2".to_owned(),
            "t3".to_owned(),
        ],
    )
    .await
    .expect_err("the missing team is reported once");
    assert_eq!(error.to_string(), "Unknown team ids: t3");
    database.close().await;
}

fn access_group_reader(database: &TestDatabase) -> PostgresAccessGroupRead {
    PostgresAccessGroupRead {
        store: Arc::new(PostgresStore {
            pool: Some(database.pool.clone()),
        }),
    }
}

async fn stored_group(database: &TestDatabase) -> AccessGroupRecord {
    access_group_reader(database)
        .find_by_id("g1")
        .await
        .expect("the stored row reads")
        .expect("the stored row exists")
}

#[tokio::test]
async fn cache_typed_record() {
    let database = TestDatabase::start().await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_AccessGroupTable" ("access_group_id", "access_group_name", "access_model_names", "access_mcp_server_ids", "access_agent_ids", "assigned_team_ids", "assigned_key_ids") VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
            &[
                &"g1",
                &"Group One",
                &vec!["m1".to_owned()],
                &vec!["mcp1".to_owned()],
                &vec!["a1".to_owned()],
                &vec!["t1".to_owned()],
                &vec!["hash-a".to_owned()],
            ],
        )
        .await;
    let record = stored_group(&database).await;
    let table = record_to_access_group_table(&record).expect("the row has every typed list");
    assert_eq!(table.access_model_names, vec!["m1"]);
    assert_eq!(table.access_mcp_server_ids, vec!["mcp1"]);
    assert_eq!(table.access_agent_ids, vec!["a1"]);
    assert_eq!(table.assigned_team_ids, vec!["t1"]);
    assert_eq!(table.assigned_key_ids, vec!["hash-a"]);
    assert_eq!(table.created_at, Some(Timestamp::Naive(record.created_at)));
    assert_eq!(table.updated_at, Some(Timestamp::Naive(record.updated_at)));
    let cache = RecordingCache::default();
    cache_access_group_record(&cache, &record)
        .await
        .expect("the record caches");
    assert_eq!(
        *cache.calls.lock().expect("cache calls"),
        vec![("g1".to_owned(), table)]
    );
    database.close().await;
}

#[tokio::test]
async fn cache_rejects_null_list() {
    let mut record = group("g1");
    record.assigned_team_ids = None;
    let cache = RecordingCache::default();
    let error = cache_access_group_record(&cache, &record)
        .await
        .expect_err("a null list is not cached");
    assert_eq!(
        error.to_string(),
        "the stored access group row has no assigned_team_ids list"
    );
    assert!(cache.calls.lock().expect("cache calls").is_empty());
}

#[tokio::test]
async fn cache_failure_propagates() {
    let cache = RecordingCache {
        calls: Mutex::new(Vec::new()),
        fail: true,
    };
    let error = cache_access_group_record(&cache, &group("g1"))
        .await
        .expect_err("the cache failure propagates");
    assert!(matches!(error, AccessGroupReadError::Cache(_)));
}

async fn insert_mirror_rows(database: &TestDatabase) {
    database
        .execute(
            r#"INSERT INTO "LiteLLM_AccessGroupTable" ("access_group_id", "access_group_name", "assigned_team_ids") VALUES ($1, $2, $3)"#,
            &[
                &"g1",
                &"Group One",
                &vec!["ghost".to_owned(), "t2".to_owned()],
            ],
        )
        .await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "access_group_ids") VALUES ($1, $2, $3), ($4, $5, $6)"#,
            &[
                &"t1",
                &"Team One",
                &vec!["g1".to_owned()],
                &"t2",
                &"Team Two",
                &Vec::<String>::new(),
            ],
        )
        .await;
}

async fn stored_team_ids(database: &TestDatabase) -> Vec<String> {
    let client = database.pool.get().await.expect("a fixture connection");
    client
        .query_one(
            r#"SELECT "assigned_team_ids" FROM "LiteLLM_AccessGroupTable" WHERE "access_group_id" = $1"#,
            &[&"g1"],
        )
        .await
        .expect("the fixture query returns a row")
        .get(0)
}

#[tokio::test]
async fn postgres_projection_repairs_without_writing() {
    let database = TestDatabase::start().await;
    insert_mirror_rows(&database).await;
    let reader = access_group_reader(&database);
    let record = reader
        .find_by_id("g1")
        .await
        .expect("the stored row reads")
        .expect("the stored row exists");
    let names = display_names(FakeNameStore::default());
    let mut responses = responses_for(&reader, &names, from_ref(&record))
        .await
        .expect("the projection answers");
    let response = responses.pop().expect("the one record has a response");
    assert_eq!(response.assigned_team_ids, vec!["t2", "t1"]);
    assert_eq!(
        response.assigned_teams,
        vec![
            resource("t2", Some("Team Two")),
            resource("t1", Some("Team One"))
        ]
    );
    assert_eq!(
        stored_team_ids(&database).await,
        vec!["ghost".to_owned(), "t2".to_owned()]
    );
    database.close().await;
}
