#![cfg(test)]

mod support;

use std::sync::Arc;

use std::collections::BTreeMap;

use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::store::UserStore;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::TeamRecord;
use rstest::rstest;

use crate::team_list_query::TeamListRejection;
use crate::team_list_query::conditions::TeamIdSearchMatch;
use crate::team_request_contracts::team_list::{TeamListEntry, TeamListItem, TeamListResponse};

use super::legacy::{TeamListResponseObject, list_team};
use super::params::{LegacyParams, UiParams, V2Params, pydantic_integer};
use super::ui::ui_view_teams;
use super::v2::list_team_v2;
use super::{TeamListError, UiError};

use support::{
    FailingStore, Fixture, access_group_insert, auth, capture_logs, database, deleted_team_insert,
    key_insert, lookup_with, membership_insert, membership_row_insert, organization_insert,
    raw_team_insert, team_access_groups, team_insert, user_insert, user_lookup,
};

fn v2_params() -> V2Params {
    V2Params {
        user_id: None,
        organization_id: None,
        team_id: None,
        team_alias: None,
        search: None,
        search_team_id_match: TeamIdSearchMatch::Exact,
        page: 1,
        page_size: 10,
        sort_by: None,
        sort_order: String::from("asc"),
        status: None,
    }
}

fn ui_params() -> UiParams {
    UiParams {
        team_id: None,
        team_alias: None,
        page: 1,
        page_size: 50,
    }
}

fn admin() -> UserAPIKeyAuth {
    auth(r#"{"user_id":"root","user_role":"proxy_admin"}"#)
}

fn viewer() -> UserAPIKeyAuth {
    auth(r#"{"user_id":"watcher","user_role":"proxy_admin_viewer"}"#)
}

fn regular(user_id: &str) -> UserAPIKeyAuth {
    auth(&format!(
        r#"{{"user_id":"{user_id}","user_role":"internal_user"}}"#
    ))
}

fn item(entry: &TeamListEntry) -> &TeamListItem {
    let TeamListEntry::Enriched(item) = entry else {
        panic!("a live page row is enriched");
    };
    item
}

fn enriched_ids(response: &TeamListResponse) -> Vec<String> {
    response
        .teams
        .iter()
        .map(|entry| item(entry).team.fields.base.team_id.clone())
        .collect()
}

fn legacy_ids(rows: &[TeamListResponseObject]) -> Vec<String> {
    rows.iter()
        .map(|row| row.team.fields.base.team_id.clone())
        .collect()
}

fn ui_ids(rows: &[TeamRecord]) -> Vec<String> {
    rows.iter().map(ui_id).collect()
}

fn ui_id(row: &TeamRecord) -> String {
    match row.fields.get("team_id") {
        Some(JsonData::String(team_id)) => team_id.clone(),
        Some(_) | None => panic!("a stored team row carries a string team_id"),
    }
}

async fn v2_ids(
    users: &UserLookup,
    caller: &UserAPIKeyAuth,
    fixture: &Fixture,
    params: &V2Params,
) -> Vec<String> {
    let response = list_team_v2(users, caller, fixture.client(), params)
        .await
        .unwrap();
    enriched_ids(&response)
}

fn assert_v2_defaults(params: &V2Params) {
    assert_eq!(params.page, 1);
    assert_eq!(params.page_size, 10);
    assert_eq!(params.sort_order, "asc");
    assert_eq!(params.search_team_id_match, TeamIdSearchMatch::Exact);
    assert!(params.user_id.is_none());
    assert!(params.organization_id.is_none());
    assert!(params.team_id.is_none());
    assert!(params.team_alias.is_none());
    assert!(params.search.is_none());
    assert!(params.sort_by.is_none());
    assert!(params.status.is_none());
}

async fn assert_v2_window(users: &UserLookup, fixture: &Fixture) {
    // an exact team_id filter narrows the page
    let mut filtered = v2_params();
    filtered.team_id = Some("t1".to_owned());
    assert_eq!(
        v2_ids(users, &admin(), fixture, &filtered).await,
        vec!["t1".to_owned()]
    );
    // the second page's offset is (page - 1) * page_size
    let mut second = v2_params();
    second.page = 2;
    second.page_size = 1;
    assert_eq!(
        v2_ids(users, &admin(), fixture, &second).await,
        vec!["t1".to_owned()]
    );
    // the page size zero the route rejects cannot divide by zero here
    let mut guarded = v2_params();
    guarded.page_size = 0;
    let response = list_team_v2(users, &admin(), fixture.client(), &guarded)
        .await
        .unwrap();
    assert_eq!(response.page_size, 0);
    assert_eq!(response.total_pages, 2);
    assert_eq!(response.teams.len(), 1);
}

#[tokio::test]
async fn v2_defaults_and_bounds() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &[], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], "2024-01-02 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let params = V2Params::default();
    assert_v2_defaults(&params);
    let page = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert_eq!(page.page, 1);
    assert_eq!(page.page_size, 10);
    assert_eq!(page.total, 2);
    assert_eq!(page.total_pages, 1);
    assert_eq!(enriched_ids(&page), vec!["t2".to_owned(), "t1".to_owned()]);
    assert_v2_window(&users, &fixture).await;
    fixture.close().await;
}

async fn assert_status_rejections(users: &UserLookup, fixture: &Fixture) {
    let mut active = v2_params();
    active.status = Some("active".to_owned());
    let admin_error = list_team_v2(users, &admin(), fixture.client(), &active)
        .await
        .unwrap_err();
    assert!(matches!(admin_error, TeamListError::InvalidStatus));
    let mut deleted = v2_params();
    deleted.status = Some("Deleted".to_owned());
    assert!(matches!(
        list_team_v2(users, &admin(), fixture.client(), &deleted)
            .await
            .unwrap_err(),
        TeamListError::InvalidStatus
    ));
    // a proxy viewer has the admin view and reaches the same status literal
    assert!(matches!(
        list_team_v2(users, &viewer(), fixture.client(), &active)
            .await
            .unwrap_err(),
        TeamListError::InvalidStatus
    ));
}

async fn assert_foreign_before_status(users: &UserLookup, fixture: &Fixture) {
    // another user's id is refused before the status literal is read
    let mut foreign = v2_params();
    foreign.user_id = Some("u3".to_owned());
    foreign.status = Some("active".to_owned());
    let denied = list_team_v2(users, &regular("u1"), fixture.client(), &foreign)
        .await
        .unwrap_err();
    assert!(matches!(
        denied.rejection(),
        Some(TeamListRejection::OtherTeams { .. })
    ));
    assert_eq!(denied.rejection().map(TeamListRejection::status), Some(401));
}

async fn assert_unreadable_user_swallowed(fixture: &Fixture) {
    // a failing user read is tolerated like LiteLLM's ValueError, so the scope rejection answers before the status literal
    let mut active = v2_params();
    active.status = Some("active".to_owned());
    let failing: Arc<dyn UserStore> = Arc::new(FailingStore);
    let broken = lookup_with(failing);
    let denied = list_team_v2(&broken, &regular("u1"), fixture.client(), &active)
        .await
        .unwrap_err();
    assert!(matches!(
        denied.rejection(),
        Some(TeamListRejection::OtherTeams { .. })
    ));
    assert_eq!(denied.rejection().map(TeamListRejection::status), Some(401));
}

#[tokio::test]
async fn scope_before_status() {
    let fixture = database(
        &[
            user_insert("u1", &[]),
            user_insert("u3", &[]),
            team_insert("t1", "one", None, &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    assert_status_rejections(&users, &fixture).await;
    // the caller's own id passes the scope and then meets the status literal
    let mut own = v2_params();
    own.user_id = Some("u1".to_owned());
    own.status = Some("active".to_owned());
    assert!(matches!(
        list_team_v2(&users, &regular("u1"), fixture.client(), &own)
            .await
            .unwrap_err(),
        TeamListError::InvalidStatus
    ));
    assert_foreign_before_status(&users, &fixture).await;
    assert_unreadable_user_swallowed(&fixture).await;
    let seen = list_team_v2(&users, &viewer(), fixture.client(), &V2Params::default())
        .await
        .unwrap();
    assert_eq!(seen.total, 1);
    fixture.close().await;
}

#[tokio::test]
async fn no_results_short_circuit() {
    let fixture = database(&user_insert("u1", &[])).await;
    // the sentinel answers without touching the team table at all
    fixture
        .execute("DROP TABLE \"LiteLLM_TeamTable\" CASCADE;")
        .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    // LiteLLM reads the membership filter for the caller's own id; an unset user_id is a 401 before any query
    params.user_id = Some("u1".to_owned());
    params.page = 3;
    params.page_size = 7;
    let response = list_team_v2(&users, &regular("u1"), fixture.client(), &params)
        .await
        .unwrap();
    assert!(response.teams.is_empty());
    assert_eq!(response.total, 0);
    assert_eq!(response.total_pages, 0);
    assert_eq!(response.page, 3);
    assert_eq!(response.page_size, 7);
    fixture.close().await;
}

#[rstest]
#[case::alias_asc(Some("team_alias"), "asc", ["t2", "t1", "t3"])]
#[case::alias_desc(Some("team_alias"), "desc", ["t3", "t1", "t2"])]
#[case::alias_upper_desc(Some("team_alias"), "DESC", ["t3", "t1", "t2"])]
#[case::alias_untrimmed_desc(Some("team_alias"), " desc", ["t2", "t1", "t3"])]
#[case::team_id_desc(Some("team_id"), "desc", ["t3", "t2", "t1"])]
#[case::created_at_asc(Some("created_at"), "asc", ["t3", "t1", "t2"])]
#[tokio::test]
async fn sort_column_order_matrix(
    #[case] sort_by: Option<&str>,
    #[case] sort_order: &str,
    #[case] expected: [&str; 3],
) {
    let fixture = database(
        &[
            team_insert("t1", "b", None, &[], "2024-01-02 00:00:00"),
            team_insert("t2", "a", None, &[], "2024-01-03 00:00:00"),
            team_insert("t3", "c", None, &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.sort_by = sort_by.map(str::to_owned);
    params.sort_order = sort_order.to_owned();
    let wanted: Vec<String> = expected.iter().map(|id| (*id).to_owned()).collect();
    assert_eq!(
        v2_ids(&users, &admin(), &fixture, &params).await,
        wanted,
        "sort_by={sort_by:?} sort_order={sort_order:?}"
    );
    fixture.close().await;
}

#[rstest]
#[case::unknown_column(Some("budget"))]
#[case::missing_column(None)]
#[tokio::test]
async fn unknown_sort_column_uses_created_at_desc(#[case] sort_by: Option<&str>) {
    let fixture = database(
        &[
            team_insert("t1", "b", None, &[], "2024-01-02 00:00:00"),
            team_insert("t2", "a", None, &[], "2024-01-03 00:00:00"),
            team_insert("t3", "c", None, &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.sort_by = sort_by.map(str::to_owned);
    assert_eq!(
        v2_ids(&users, &admin(), &fixture, &params).await,
        vec!["t2".to_owned(), "t1".to_owned(), "t3".to_owned()],
        "sort_by={sort_by:?}"
    );
    fixture.close().await;
}

fn assert_enriched_first(first: &TeamListItem) {
    assert_eq!(first.members_count, 2);
    assert_eq!(first.keys_count, 3);
    assert_eq!(
        first.access_group_models.as_deref(),
        Some(["m1".to_owned(), "m2".to_owned(), "m3".to_owned()].as_slice())
    );
    assert_eq!(
        first.access_group_mcp_server_ids.as_deref(),
        Some(["s1".to_owned()].as_slice())
    );
    assert_eq!(
        first.access_group_agent_ids.as_deref(),
        Some(["a1".to_owned()].as_slice())
    );
    assert!(first.team.fields.litellm_model_table.is_none());
}

fn assert_plain_second(second: &TeamListItem) {
    assert_eq!(second.members_count, 0);
    assert_eq!(second.keys_count, 1);
    assert!(second.access_group_models.is_none());
    assert!(second.access_group_mcp_server_ids.is_none());
    assert!(second.access_group_agent_ids.is_none());
}

#[tokio::test]
async fn live_counts_and_group_unions() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &["u1", "u2"], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], "2024-01-02 00:00:00"),
            team_access_groups("t1", &["g1", "g2", "missing"]),
            key_insert("k1", "t1"),
            key_insert("k2", "t1"),
            key_insert("k3", "t1"),
            key_insert("k4", "t2"),
            access_group_insert("g1", Some(&["m1", "m2"]), None, Some(&["a1"])),
            access_group_insert("g2", Some(&["m2", "m3"]), Some(&["s1"]), None),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.sort_by = Some("team_id".to_owned());
    params.page_size = 10;
    let response = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert_eq!(
        enriched_ids(&response),
        vec!["t1".to_owned(), "t2".to_owned()]
    );
    assert_enriched_first(item(&response.teams[0]));
    assert_plain_second(item(&response.teams[1]));
    fixture.close().await;
}

#[tokio::test]
async fn deleted_page_projection() {
    let fixture = database(
        &[
            deleted_team_insert("gone", &["u1"]),
            team_insert("live", "live", None, &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    // a deleted page reads no keys and builds no group enrichment
    fixture
        .execute("DROP TABLE \"LiteLLM_VerificationToken\" CASCADE;")
        .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.status = Some("deleted".to_owned());
    let response = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert_eq!(response.total, 1);
    assert_eq!(response.page_size, 10);
    assert_eq!(response.total_pages, 1);
    let [entry] = response.teams.as_slice() else {
        panic!("the deleted page holds exactly one row");
    };
    let TeamListEntry::Deleted(row) = entry else {
        panic!("a deleted page row is a deleted row");
    };
    assert_eq!(row.team.fields.base.team_id, "gone");
    assert!(row.team.fields.base.team_alias.is_none());
    assert!(row.audit.deleted_at.is_some());
    let text = serde_json::to_string(entry).unwrap();
    assert!(text.contains("\"deleted_at\""));
    assert!(!text.contains("members_count"));
    assert!(!text.contains("keys_count"));
    assert!(!text.contains("litellm_model_table"));
    fixture.close().await;
}

#[tokio::test]
async fn null_required_lists_read_as_empty() {
    // the generated Prisma client validates a NULL required list into [] before either list route decodes the row
    let fixture = database(&raw_team_insert("raw", "Raw", "[]", "2024-01-01 00:00:00")).await;
    let users = user_lookup(&fixture.store);
    let response = list_team_v2(&users, &admin(), fixture.client(), &v2_params())
        .await
        .unwrap();
    let v2_row = item(&response.teams[0]);
    assert!(v2_row.team.fields.base.admins.is_empty());
    assert!(v2_row.team.fields.base.members.is_empty());
    assert!(v2_row.team.fields.base.models.is_empty());
    let legacy_rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    let legacy_row = &legacy_rows[0].team.fields.base;
    assert!(legacy_row.admins.is_empty());
    assert!(legacy_row.members.is_empty());
    assert!(legacy_row.models.is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn stored_floats_read_as_floats() {
    // the generated Prisma client hands a Float column to Python as a float, so 0 reaches the body as 0.0
    let fixture = database(
        &[
            team_insert("t1", "One", None, &["u1"], "2024-01-01 00:00:00"),
            membership_row_insert("u1", "t1"),
            key_insert("k1", "t1"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let response = list_team_v2(&users, &admin(), fixture.client(), &v2_params())
        .await
        .unwrap();
    let v2_text = serde_json::to_string(&response.teams[0]).unwrap();
    assert!(v2_text.contains("\"spend\":0.0"));
    let legacy_rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    let legacy_text = serde_json::to_string(&legacy_rows[0]).unwrap();
    assert!(legacy_text.contains("\"total_spend\":0.0"));
    let JsonData::Object(key) = &legacy_rows[0].keys[0] else {
        panic!("a stored key row is an object");
    };
    assert_eq!(key.get("models"), Some(&JsonData::Array(Vec::new())));
    let key_text = serde_json::to_string(key).unwrap();
    assert!(key_text.contains("\"spend\":0.0"));
    fixture.close().await;
}

async fn assert_saturated_page(users: &UserLookup, fixture: &Fixture) {
    // a page beyond i64 saturates the offset instead of overflowing (documented deviation)
    let mut saturated = v2_params();
    saturated.page = i64::MAX;
    saturated.page_size = 100;
    let response = list_team_v2(users, &admin(), fixture.client(), &saturated)
        .await
        .unwrap();
    assert!(response.teams.is_empty());
    assert_eq!(response.total, 3);
    assert_eq!(response.page, i64::MAX);
    assert_eq!(response.page_size, 100);
    assert_eq!(response.total_pages, 1);
}

#[tokio::test]
async fn page_beyond_total() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &[], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], "2024-01-02 00:00:00"),
            team_insert("t3", "three", None, &[], "2024-01-03 00:00:00"),
        ]
        .concat(),
    )
    .await;
    // the empty page still counts, and does not read keys for the rows it never saw
    fixture
        .execute("DROP TABLE \"LiteLLM_VerificationToken\" CASCADE;")
        .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.page = 5;
    params.page_size = 2;
    let response = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert!(response.teams.is_empty());
    assert_eq!(response.total, 3);
    assert_eq!(response.page, 5);
    assert_eq!(response.page_size, 2);
    assert_eq!(response.total_pages, 2);
    assert_saturated_page(&users, &fixture).await;
    fixture.close().await;
}

enum LegacyScopeCase {
    Teams(Vec<&'static str>),
    Refused,
}

// the legacy scope rules, one case per caller and query
async fn assert_legacy_scope(users: &UserLookup, fixture: &Fixture) {
    let cases = vec![
        (regular("u1"), None, LegacyScopeCase::Teams(vec!["shared"])),
        (
            regular("u1"),
            Some("u1"),
            LegacyScopeCase::Teams(vec!["outside"]),
        ),
        (
            admin(),
            Some(""),
            LegacyScopeCase::Teams(vec!["outside", "shared"]),
        ),
        (regular("u3"), Some("u1"), LegacyScopeCase::Refused),
        (regular("u3"), Some("u3"), LegacyScopeCase::Teams(vec![])),
        (regular("u3"), None, LegacyScopeCase::Refused),
        // a caller row that is absent is no org-admin scope, not an error
        (
            regular("ghost"),
            Some("ghost"),
            LegacyScopeCase::Teams(vec![]),
        ),
        (regular("ghost"), None, LegacyScopeCase::Refused),
        (
            viewer(),
            None,
            LegacyScopeCase::Teams(vec!["outside", "shared"]),
        ),
    ]
    .into_boxed_slice();
    for (caller, user_id, outcome) in cases {
        run_legacy_scope_case(users, fixture, &caller, user_id, outcome).await;
    }
}

async fn run_legacy_scope_case(
    users: &UserLookup,
    fixture: &Fixture,
    caller: &UserAPIKeyAuth,
    user_id: Option<&str>,
    outcome: LegacyScopeCase,
) {
    let params = LegacyParams {
        user_id: user_id.map(str::to_owned),
        organization_id: None,
    };
    match outcome {
        LegacyScopeCase::Teams(expected) => {
            let rows = list_team(users, caller, fixture.client(), &params)
                .await
                .unwrap();
            let wanted: Vec<String> = expected.iter().map(|id| (*id).to_owned()).collect();
            assert_eq!(legacy_ids(&rows), wanted);
        }
        LegacyScopeCase::Refused => {
            let error = list_team(users, caller, fixture.client(), &params)
                .await
                .unwrap_err();
            assert_eq!(error.rejection().map(TeamListRejection::status), Some(401));
        }
    }
}

fn legacy_scope_seed() -> String {
    [
        organization_insert("org-1"),
        organization_insert("org-2"),
        user_insert("u1", &[]),
        user_insert("u3", &[]),
        membership_insert("u1", "org-1", "org_admin"),
        team_insert(
            "shared",
            "shared",
            Some("org-1"),
            &["u2"],
            "2024-01-01 00:00:00",
        ),
        team_insert(
            "outside",
            "outside",
            Some("org-2"),
            &["u1"],
            "2024-01-02 00:00:00",
        ),
    ]
    .concat()
}

#[tokio::test]
async fn legacy_explicit_self_scope() {
    let fixture = database(&legacy_scope_seed()).await;
    let users = user_lookup(&fixture.store);
    Box::pin(assert_legacy_scope(&users, &fixture)).await;
    fixture.close().await;
}

#[tokio::test]
async fn legacy_memberships_and_keys() {
    let fixture = database(
        &[
            user_insert("u1", &["t1"]),
            team_insert("t1", "z", None, &["u1"], "2024-01-01 00:00:00"),
            team_insert("t2", "a", None, &[], "2024-01-02 00:00:00"),
            membership_row_insert("u1", "t1"),
            key_insert("k1", "t1"),
            key_insert("k2", "t1"),
            key_insert("k3", "t2"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    // rows are sorted by alias, not by the query's order
    assert_eq!(legacy_ids(&rows), vec!["t2".to_owned(), "t1".to_owned()]);
    assert!(rows[0].team_memberships.is_empty());
    assert_eq!(rows[0].keys.len(), 1);
    assert_eq!(key_team_id(&rows[0].keys[0]), "t2");
    assert_eq!(rows[1].team_memberships.len(), 1);
    let JsonData::Object(membership) = &rows[1].team_memberships[0] else {
        panic!("a stored membership row is an object");
    };
    assert_eq!(
        membership.get("user_id"),
        Some(&JsonData::String("u1".to_owned()))
    );
    assert_eq!(
        membership.get("team_id"),
        Some(&JsonData::String("t1".to_owned()))
    );
    assert_eq!(membership.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(rows[1].keys.len(), 2);
    assert!(rows[1].keys.iter().all(|key| key_team_id(key) == "t1"));
    fixture.close().await;
}

fn key_team_id(key: &JsonData) -> &str {
    let JsonData::Object(fields) = key else {
        panic!("a stored key row is an object");
    };
    let Some(JsonData::String(team_id)) = fields.get("team_id") else {
        panic!("a stored key row carries its team_id");
    };
    team_id
}

#[tokio::test]
async fn legacy_alias_sort() {
    let fixture = database(
        &[
            organization_insert("org-1"),
            organization_insert("org-2"),
            team_insert("t-null", "", None, &[], "2024-01-01 00:00:00"),
            team_insert("t-a", "a", Some("org-1"), &[], "2024-01-02 00:00:00"),
            team_insert("t-b", "b", None, &[], "2024-01-03 00:00:00"),
            team_insert("t-c", "c", Some("org-2"), &[], "2024-01-04 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let all = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    assert_eq!(
        legacy_ids(&all),
        vec![
            "t-null".to_owned(),
            "t-a".to_owned(),
            "t-b".to_owned(),
            "t-c".to_owned()
        ]
    );
    fixture.close().await;
}

#[rstest]
#[case::default_organization("default_organization", &["t-null", "t-b"])]
#[case::first_organization("org-1", &["t-a"])]
#[case::second_organization("org-2", &["t-c"])]
#[case::missing_organization("org-9", &[])]
#[tokio::test]
async fn legacy_organization_filter(#[case] organization_id: &str, #[case] expected: &[&str]) {
    let fixture = database(
        &[
            organization_insert("org-1"),
            organization_insert("org-2"),
            team_insert("t-null", "", None, &[], "2024-01-01 00:00:00"),
            team_insert("t-a", "a", Some("org-1"), &[], "2024-01-02 00:00:00"),
            team_insert("t-b", "b", None, &[], "2024-01-03 00:00:00"),
            team_insert("t-c", "c", Some("org-2"), &[], "2024-01-04 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let params = LegacyParams {
        user_id: None,
        organization_id: Some(organization_id.to_owned()),
    };
    let rows = list_team(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    let wanted: Vec<String> = expected.iter().map(|id| (*id).to_owned()).collect();
    assert_eq!(
        legacy_ids(&rows),
        wanted,
        "organization_id={organization_id}"
    );
    fixture.close().await;
}

#[tokio::test]
async fn invalid_team_logged_and_dropped() {
    let fixture = database(
        &[
            team_insert("good", "good", None, &[], "2024-01-01 00:00:00"),
            raw_team_insert(
                "bad-team",
                "bad",
                r#"[{"user_id":"u9"}]"#,
                "2024-01-02 00:00:00",
            ),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let (logs, _guard) = capture_logs();
    let rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    assert_eq!(legacy_ids(&rows), vec!["good".to_owned()]);
    let text = logs.text();
    assert!(text.contains("Invalid team object for team_id: bad-team"));
    assert!(text.contains("Error:"));
    // the per-team conversion failure is contained, a query failure is not
    fixture
        .execute("DROP TABLE \"LiteLLM_VerificationToken\" CASCADE;")
        .await;
    let error = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap_err();
    assert!(matches!(error, TeamListError::Database(_)));
    fixture.close().await;
}

fn ui_fixture_rows() -> Vec<String> {
    vec![
        team_insert("alpha", "Alpha Team", None, &["u1"], "2024-01-01 00:00:00"),
        team_insert("beta", "Beta Team", None, &["u2"], "2024-01-02 00:00:00"),
        raw_team_insert(
            "raw",
            "Raw Team",
            r#"[{"user_id":"u7","role":"user"}]"#,
            "2024-01-03 00:00:00",
        ),
        raw_team_insert("empty", "Empty Team", "{}", "2023-12-31 00:00:00"),
    ]
}

async fn assert_ui_defaults(fixture: &Fixture) {
    let defaults = ui_view_teams(fixture.client(), &UiParams::default())
        .await
        .unwrap();
    // no filter is passed to the query, and rows come newest first
    assert_eq!(
        ui_ids(&defaults),
        vec![
            "raw".to_owned(),
            "beta".to_owned(),
            "alpha".to_owned(),
            "empty".to_owned()
        ]
    );
}

async fn assert_ui_and_search(fixture: &Fixture) {
    // both filters are case-insensitive contains predicates joined with AND
    let mut params = ui_params();
    params.team_id = Some("ALP".to_owned());
    params.team_alias = Some("TEAM".to_owned());
    let matched = ui_view_teams(fixture.client(), &params).await.unwrap();
    assert_eq!(ui_ids(&matched), vec!["alpha".to_owned()]);
    let mut both = ui_params();
    both.team_id = Some("alpha".to_owned());
    both.team_alias = Some("beta".to_owned());
    assert!(
        ui_view_teams(fixture.client(), &both)
            .await
            .unwrap()
            .is_empty()
    );
}

fn assert_prisma_defaults(row: &TeamRecord) {
    let fields = [
        ("litellm_organization_table", JsonData::Null),
        ("litellm_model_table", JsonData::Null),
        ("object_permission", JsonData::Null),
        ("projects", JsonData::Null),
        ("admins", JsonData::Array(Vec::new())),
        ("members", JsonData::Array(Vec::new())),
        ("models", JsonData::Array(Vec::new())),
        ("team_member_permissions", JsonData::Array(Vec::new())),
        ("access_group_ids", JsonData::Array(Vec::new())),
        ("policies", JsonData::Array(Vec::new())),
        ("default_team_member_models", JsonData::Array(Vec::new())),
    ];
    for (name, expected) in fields {
        assert_eq!(row.fields.get(name), Some(&expected), "{name}");
    }
}

async fn assert_prisma_row_shape(fixture: &Fixture) {
    // the row is the generated Prisma model: unused relations are null, NULL required lists are [] and Float columns stay floats
    let mut params = ui_params();
    params.team_id = Some("empty".to_owned());
    let rows = ui_view_teams(fixture.client(), &params).await.unwrap();
    assert_eq!(
        rows[0].fields.get("members_with_roles"),
        Some(&JsonData::Object(BTreeMap::new()))
    );
    assert_prisma_defaults(&rows[0]);
    assert!(
        serde_json::to_string(&rows[0].fields)
            .unwrap()
            .contains("\"spend\":0.0")
    );
}

async fn assert_stored_roster(fixture: &Fixture) {
    // a stored member comes back as stored, without a field the database never wrote
    let mut raw = ui_params();
    raw.team_id = Some("raw".to_owned());
    let raw_rows = ui_view_teams(fixture.client(), &raw).await.unwrap();
    let Some(JsonData::Array(members)) = raw_rows[0].fields.get("members_with_roles") else {
        panic!("a stored roster is a list");
    };
    assert_eq!(members.len(), 1);
    let JsonData::Object(stored) = &members[0] else {
        panic!("a stored member is an object");
    };
    assert_eq!(
        stored.get("user_id"),
        Some(&JsonData::String("u7".to_owned()))
    );
    assert_eq!(
        stored.get("role"),
        Some(&JsonData::String("user".to_owned()))
    );
    assert!(!stored.contains_key("user_email"));
}

#[tokio::test]
async fn ui_defaults_and_and_search() {
    let fixture = database(&ui_fixture_rows().concat()).await;
    assert_ui_defaults(&fixture).await;
    assert_ui_and_search(&fixture).await;
    assert_prisma_row_shape(&fixture).await;
    assert_stored_roster(&fixture).await;
    fixture.close().await;
}

async fn assert_empty_filters(fixture: &Fixture) {
    // empty filters are falsy in LiteLLM and add no predicate
    let mut unfiltered = ui_params();
    unfiltered.team_id = Some(String::new());
    unfiltered.team_alias = Some(String::new());
    let rows = ui_view_teams(fixture.client(), &unfiltered).await.unwrap();
    assert_eq!(
        ui_ids(&rows),
        vec!["t3".to_owned(), "t2".to_owned(), "t1".to_owned()]
    );
}

async fn assert_ui_page_window(fixture: &Fixture) {
    let mut second = ui_params();
    second.page = 2;
    second.page_size = 1;
    let rows = ui_view_teams(fixture.client(), &second).await.unwrap();
    assert_eq!(ui_ids(&rows), vec!["t2".to_owned()]);
    let mut beyond = ui_params();
    beyond.page = 9;
    beyond.page_size = 1;
    assert!(
        ui_view_teams(fixture.client(), &beyond)
            .await
            .unwrap()
            .is_empty()
    );
    // the page size zero the route rejects still asks for one row
    let mut guarded = ui_params();
    guarded.page_size = 0;
    assert_eq!(
        ui_view_teams(fixture.client(), &guarded)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn ui_empty_filter_and_page() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &[], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], "2024-01-02 00:00:00"),
            team_insert("t3", "three", None, &[], "2024-01-03 00:00:00"),
        ]
        .concat(),
    )
    .await;
    assert_empty_filters(&fixture).await;
    assert_ui_page_window(&fixture).await;
    fixture.close().await;
}

#[tokio::test]
async fn ui_middleware_policy() {
    let fixture = database(&team_insert("t1", "one", None, &[], "2024-01-01 00:00:00")).await;
    // the ui route takes no caller and applies no local role check
    let rows = ui_view_teams(fixture.client(), &UiParams::default())
        .await
        .unwrap();
    assert_eq!(ui_ids(&rows), vec!["t1".to_owned()]);
    // the v2 route checks the same caller's scope itself
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.user_id = Some("other".to_owned());
    let denied = list_team_v2(&users, &regular("u1"), fixture.client(), &params)
        .await
        .unwrap_err();
    assert_eq!(denied.rejection().map(TeamListRejection::status), Some(401));
    fixture.close().await;
}

#[tokio::test]
async fn ui_query_error() {
    let fixture = database("").await;
    fixture
        .execute("DROP TABLE \"LiteLLM_TeamTable\" CASCADE;")
        .await;
    let error = ui_view_teams(fixture.client(), &UiParams::default())
        .await
        .unwrap_err();
    assert!(matches!(error, UiError::Database(_)));
    assert!(format!("Error searching teams: {error}").contains("Error searching teams: "));
    fixture.close().await;
}

#[rstest]
#[case::plain("5", Some(5))]
#[case::padded(" 5 ", Some(5))]
#[case::negative("-5", Some(-5))]
#[case::signed_fraction("+5.0", Some(5))]
#[case::underscored("1_0", Some(10))]
#[case::underscored_fraction("1_0_0.00", Some(100))]
#[case::minimum("-9223372036854775808", Some(i64::MIN))]
#[case::fraction("5.5", None)]
#[case::trailing_dot("5.", None)]
#[case::leading_dot(".5", None)]
#[case::zero_fraction_dot(".0", None)]
#[case::text("abc", None)]
#[case::leading_underscore("_5", None)]
#[case::trailing_underscore("5_", None)]
#[case::doubled_underscore("1__0", None)]
#[case::double_sign("--5", None)]
#[case::overflow("99999999999999999999", None)]
fn pydantic_integer_reads_python_int_text(#[case] text: &str, #[case] expected: Option<i64>) {
    assert_eq!(pydantic_integer(text), expected, "{text:?}");
}
