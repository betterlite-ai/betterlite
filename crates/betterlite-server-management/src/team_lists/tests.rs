#![cfg(test)]

mod support;

use std::sync::Arc;

use std::collections::BTreeMap;

use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::store::UserStore;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::TeamRecord;

use crate::team_list_query::conditions::TeamIdSearchMatch;
use crate::team_list_query::{TeamListQueryError, TeamListRejection};
use crate::team_request_contracts::team_list::{TeamListEntry, TeamListItem, TeamListResponse};

use super::legacy::{TeamListResponseObject, list_team};
use super::params::{LegacyParams, UiParams, V2Params, skip};
use super::ui::ui_view_teams;
use super::v2::list_team_v2;
use super::{TeamListError, UiError};

use support::{
    FailingStore, Fixture, access_group_insert, auth, capture_logs, database, deleted_team_insert,
    key_insert, lookup_with, membership_insert, membership_row_insert, organization_insert,
    raw_team_insert, team_insert, user_insert, user_lookup,
};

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
    rows.iter()
        .map(|row| match row.fields.get("team_id") {
            Some(JsonData::String(team_id)) => team_id.clone(),
            Some(_) | None => panic!("a stored team row carries a string team_id"),
        })
        .collect()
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

#[tokio::test]
async fn v2_defaults_and_bounds() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &[], &[], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], &[], "2024-01-02 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let params = V2Params::default();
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
    let page = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert_eq!(page.page, 1);
    assert_eq!(page.page_size, 10);
    assert_eq!(page.total, 2);
    assert_eq!(page.total_pages, 1);
    assert_eq!(enriched_ids(&page), vec!["t2".to_owned(), "t1".to_owned()]);
    // an exact team_id filter narrows the page
    let filtered = V2Params {
        team_id: Some("t1".to_owned()),
        ..V2Params::default()
    };
    assert_eq!(
        v2_ids(&users, &admin(), &fixture, &filtered).await,
        vec!["t1".to_owned()]
    );
    // the second page's offset is (page - 1) * page_size
    let second = V2Params {
        page: 2,
        page_size: 1,
        ..V2Params::default()
    };
    assert_eq!(
        v2_ids(&users, &admin(), &fixture, &second).await,
        vec!["t1".to_owned()]
    );
    // the page size zero the route rejects cannot divide by zero here
    let guarded = V2Params {
        page_size: 0,
        ..V2Params::default()
    };
    let response = list_team_v2(&users, &admin(), fixture.client(), &guarded)
        .await
        .unwrap();
    assert_eq!(response.page_size, 0);
    assert_eq!(response.total_pages, 2);
    assert_eq!(response.teams.len(), 1);
    fixture.close().await;
}

#[tokio::test]
async fn scope_before_status() {
    let fixture = database(
        &[
            user_insert("u1", &[]),
            user_insert("u3", &[]),
            team_insert("t1", "one", None, &[], &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let active = V2Params {
        status: Some("active".to_owned()),
        ..V2Params::default()
    };
    let admin_error = list_team_v2(&users, &admin(), fixture.client(), &active)
        .await
        .unwrap_err();
    assert!(matches!(admin_error, TeamListError::InvalidStatus));
    let deleted = V2Params {
        status: Some("Deleted".to_owned()),
        ..V2Params::default()
    };
    assert!(matches!(
        list_team_v2(&users, &admin(), fixture.client(), &deleted)
            .await
            .unwrap_err(),
        TeamListError::InvalidStatus
    ));
    // another user's id is refused before the status literal is read
    let foreign = V2Params {
        user_id: Some("u3".to_owned()),
        status: Some("active".to_owned()),
        ..V2Params::default()
    };
    let denied = list_team_v2(&users, &regular("u1"), fixture.client(), &foreign)
        .await
        .unwrap_err();
    assert!(matches!(
        denied.rejection(),
        Some(TeamListRejection::OtherTeams { .. })
    ));
    assert_eq!(denied.rejection().map(TeamListRejection::status), Some(401));
    // the caller's own id passes the scope and then meets the status literal
    let own = V2Params {
        user_id: Some("u1".to_owned()),
        status: Some("active".to_owned()),
        ..V2Params::default()
    };
    assert!(matches!(
        list_team_v2(&users, &regular("u1"), fixture.client(), &own)
            .await
            .unwrap_err(),
        TeamListError::InvalidStatus
    ));
    // a proxy viewer has the admin view and reaches the same status literal
    assert!(matches!(
        list_team_v2(&users, &viewer(), fixture.client(), &active)
            .await
            .unwrap_err(),
        TeamListError::InvalidStatus
    ));
    let seen = list_team_v2(&users, &viewer(), fixture.client(), &V2Params::default())
        .await
        .unwrap();
    assert_eq!(seen.total, 1);
    // a failing user read escapes before the status literal
    let failing: Arc<dyn UserStore> = Arc::new(FailingStore);
    let broken = lookup_with(failing);
    let lookup_error = list_team_v2(&broken, &regular("u1"), fixture.client(), &active)
        .await
        .unwrap_err();
    assert!(lookup_error.rejection().is_none());
    assert!(matches!(
        &lookup_error,
        TeamListError::Query(TeamListQueryError::Lookup(_))
    ));
    fixture.close().await;
}

#[tokio::test]
async fn no_results_short_circuit() {
    let fixture = database(&user_insert("u1", &[])).await;
    // the sentinel answers without touching the team table at all
    fixture.execute("DROP TABLE \"LiteLLM_TeamTable\";").await;
    let users = user_lookup(&fixture.store);
    let params = V2Params {
        page: 3,
        page_size: 7,
        ..V2Params::default()
    };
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

#[tokio::test]
async fn sort_column_order_matrix() {
    let fixture = database(
        &[
            team_insert("t1", "b", None, &[], &[], "2024-01-02 00:00:00"),
            team_insert("t2", "a", None, &[], &[], "2024-01-03 00:00:00"),
            team_insert("t3", "c", None, &[], &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    let cases = [
        (
            Some("team_alias"),
            "asc",
            vec!["t2".to_owned(), "t1".to_owned(), "t3".to_owned()],
        ),
        (
            Some("team_alias"),
            "desc",
            vec!["t3".to_owned(), "t1".to_owned(), "t2".to_owned()],
        ),
        (
            Some("team_alias"),
            "DESC",
            vec!["t3".to_owned(), "t1".to_owned(), "t2".to_owned()],
        ),
        (
            Some("team_alias"),
            " desc",
            vec!["t2".to_owned(), "t1".to_owned(), "t3".to_owned()],
        ),
        (
            Some("team_id"),
            "desc",
            vec!["t3".to_owned(), "t2".to_owned(), "t1".to_owned()],
        ),
        (
            Some("created_at"),
            "asc",
            vec!["t3".to_owned(), "t1".to_owned(), "t2".to_owned()],
        ),
    ];
    for (sort_by, sort_order, expected) in cases {
        let params = V2Params {
            sort_by: sort_by.map(str::to_owned),
            sort_order: sort_order.to_owned(),
            ..V2Params::default()
        };
        assert_eq!(
            v2_ids(&users, &admin(), &fixture, &params).await,
            expected,
            "sort_by={sort_by:?} sort_order={sort_order:?}"
        );
    }
    // an unknown or missing column ignores sort_order and sorts created_at descending
    for sort_by in [Some("budget"), None] {
        let params = V2Params {
            sort_by: sort_by.map(str::to_owned),
            sort_order: String::from("asc"),
            ..V2Params::default()
        };
        assert_eq!(
            v2_ids(&users, &admin(), &fixture, &params).await,
            vec!["t2".to_owned(), "t1".to_owned(), "t3".to_owned()],
            "sort_by={sort_by:?}"
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn live_counts_and_group_unions() {
    let fixture = database(
        &[
            team_insert(
                "t1",
                "one",
                None,
                &["u1", "u2"],
                &["g1", "g2", "missing"],
                "2024-01-01 00:00:00",
            ),
            team_insert("t2", "two", None, &[], &[], "2024-01-02 00:00:00"),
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
    let params = V2Params {
        sort_by: Some("team_id".to_owned()),
        page_size: 10,
        ..V2Params::default()
    };
    let response = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert_eq!(
        enriched_ids(&response),
        vec!["t1".to_owned(), "t2".to_owned()]
    );
    let first = item(&response.teams[0]);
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
    let second = item(&response.teams[1]);
    assert_eq!(second.members_count, 0);
    assert_eq!(second.keys_count, 1);
    assert!(second.access_group_models.is_none());
    assert!(second.access_group_mcp_server_ids.is_none());
    assert!(second.access_group_agent_ids.is_none());
    fixture.close().await;
}

#[tokio::test]
async fn deleted_page_projection() {
    let fixture = database(
        &[
            deleted_team_insert("gone", &["u1"]),
            team_insert("live", "live", None, &[], &[], "2024-01-01 00:00:00"),
        ]
        .concat(),
    )
    .await;
    // a deleted page reads no keys and builds no group enrichment
    fixture
        .execute("DROP TABLE \"LiteLLM_VerificationToken\";")
        .await;
    let users = user_lookup(&fixture.store);
    let params = V2Params {
        status: Some("deleted".to_owned()),
        ..V2Params::default()
    };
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
async fn page_beyond_total() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &[], &[], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], &[], "2024-01-02 00:00:00"),
            team_insert("t3", "three", None, &[], &[], "2024-01-03 00:00:00"),
        ]
        .concat(),
    )
    .await;
    // the empty page still counts, and does not read keys for the rows it never saw
    fixture
        .execute("DROP TABLE \"LiteLLM_VerificationToken\";")
        .await;
    let users = user_lookup(&fixture.store);
    let params = V2Params {
        page: 5,
        page_size: 2,
        ..V2Params::default()
    };
    let response = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    assert!(response.teams.is_empty());
    assert_eq!(response.total, 3);
    assert_eq!(response.page, 5);
    assert_eq!(response.page_size, 2);
    assert_eq!(response.total_pages, 2);
    // a page beyond i64 saturates the offset instead of overflowing (documented deviation)
    assert_eq!(skip(i64::MAX, 100), i64::MAX);
    fixture.close().await;
}

#[tokio::test]
async fn legacy_explicit_self_scope() {
    let fixture = database(
        &[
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
                &[],
                "2024-01-01 00:00:00",
            ),
            team_insert(
                "outside",
                "outside",
                Some("org-2"),
                &["u1"],
                &[],
                "2024-01-02 00:00:00",
            ),
        ]
        .concat(),
    )
    .await;
    let users = user_lookup(&fixture.store);
    // an org admin without a user filter sees the administered organization's teams
    let org_admin = list_team(
        &users,
        &regular("u1"),
        fixture.client(),
        &LegacyParams::default(),
    )
    .await
    .unwrap();
    assert_eq!(legacy_ids(&org_admin), vec!["shared".to_owned()]);
    // the caller's own query reads every team, then keeps the roster hits
    let own = LegacyParams {
        user_id: Some("u1".to_owned()),
        organization_id: None,
    };
    let own_rows = list_team(&users, &regular("u1"), fixture.client(), &own)
        .await
        .unwrap();
    assert_eq!(legacy_ids(&own_rows), vec!["outside".to_owned()]);
    // an empty user id is falsy and adds no roster restriction
    let blank = LegacyParams {
        user_id: Some(String::new()),
        organization_id: None,
    };
    let blank_rows = list_team(&users, &admin(), fixture.client(), &blank)
        .await
        .unwrap();
    assert_eq!(
        legacy_ids(&blank_rows),
        vec!["outside".to_owned(), "shared".to_owned()]
    );
    // an ordinary user naming another user gets no explicit scope
    let foreign = LegacyParams {
        user_id: Some("u1".to_owned()),
        organization_id: None,
    };
    let denied = list_team(&users, &regular("u3"), fixture.client(), &foreign)
        .await
        .unwrap_err();
    assert_eq!(denied.rejection().map(TeamListRejection::status), Some(401));
    // a plain user without an org admin role may still read their own query
    let own_plain = LegacyParams {
        user_id: Some("u3".to_owned()),
        organization_id: None,
    };
    assert!(
        list_team(&users, &regular("u3"), fixture.client(), &own_plain)
            .await
            .unwrap()
            .is_empty()
    );
    // and without a user filter the ordinary user is refused outright
    let denied = list_team(
        &users,
        &regular("u3"),
        fixture.client(),
        &LegacyParams::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        denied.rejection(),
        Some(TeamListRejection::OtherTeams { .. })
    ));
    let seen = list_team(
        &users,
        &viewer(),
        fixture.client(),
        &LegacyParams::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        legacy_ids(&seen),
        vec!["outside".to_owned(), "shared".to_owned()]
    );
    fixture.close().await;
}

#[tokio::test]
async fn legacy_memberships_and_keys() {
    let fixture = database(
        &[
            user_insert("u1", &["t1"]),
            team_insert("t1", "z", None, &["u1"], &[], "2024-01-01 00:00:00"),
            team_insert("t2", "a", None, &[], &[], "2024-01-02 00:00:00"),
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
    assert_eq!(rows[1].team_memberships[0].user_id, "u1");
    assert_eq!(rows[1].team_memberships[0].team_id, "t1");
    assert!(rows[1].team_memberships[0].budget_id.is_none());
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
async fn legacy_alias_and_org_filter() {
    let fixture = database(
        &[
            organization_insert("org-1"),
            organization_insert("org-2"),
            team_insert("t-null", "", None, &[], &[], "2024-01-01 00:00:00"),
            team_insert("t-a", "a", Some("org-1"), &[], &[], "2024-01-02 00:00:00"),
            team_insert("t-b", "b", None, &[], &[], "2024-01-03 00:00:00"),
            team_insert("t-c", "c", Some("org-2"), &[], &[], "2024-01-04 00:00:00"),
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
    let cases = [
        ("default_organization", vec!["t-null", "t-b"]),
        ("org-1", vec!["t-a"]),
        ("org-2", vec!["t-c"]),
        ("org-9", vec![]),
    ];
    for (organization_id, expected) in cases {
        let params = LegacyParams {
            user_id: None,
            organization_id: Some(organization_id.to_owned()),
        };
        let rows = list_team(&users, &admin(), fixture.client(), &params)
            .await
            .unwrap();
        assert_eq!(
            legacy_ids(&rows),
            expected,
            "organization_id={organization_id}"
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn invalid_team_logged_and_dropped() {
    let fixture = database(
        &[
            team_insert("good", "good", None, &[], &[], "2024-01-01 00:00:00"),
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
        .execute("DROP TABLE \"LiteLLM_VerificationToken\";")
        .await;
    let error = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap_err();
    assert!(matches!(error, TeamListError::Database(_)));
    fixture.close().await;
}

#[tokio::test]
async fn ui_defaults_and_and_search() {
    let fixture = database(
        &[
            team_insert(
                "alpha",
                "Alpha Team",
                None,
                &["u1"],
                &[],
                "2024-01-01 00:00:00",
            ),
            team_insert(
                "beta",
                "Beta Team",
                None,
                &["u2"],
                &[],
                "2024-01-02 00:00:00",
            ),
            raw_team_insert(
                "raw",
                "Raw Team",
                r#"[{"user_id":"u7","role":"user"}]"#,
                "2024-01-03 00:00:00",
            ),
            raw_team_insert("empty", "Empty Team", "{}", "2023-12-31 00:00:00"),
        ]
        .concat(),
    )
    .await;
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
    // both filters are case-insensitive contains predicates joined with AND
    let params = UiParams {
        team_id: Some("ALP".to_owned()),
        team_alias: Some("TEAM".to_owned()),
        ..UiParams::default()
    };
    let matched = ui_view_teams(fixture.client(), &params).await.unwrap();
    assert_eq!(ui_ids(&matched), vec!["alpha".to_owned()]);
    let both = UiParams {
        team_id: Some("alpha".to_owned()),
        team_alias: Some("beta".to_owned()),
        ..UiParams::default()
    };
    assert!(
        ui_view_teams(fixture.client(), &both)
            .await
            .unwrap()
            .is_empty()
    );
    // the row is the generated Prisma model: the stored empty roster object stays an object,
    // the relations the query did not include are null, and Float columns serialize as floats
    let empty = UiParams {
        team_id: Some("empty".to_owned()),
        ..UiParams::default()
    };
    let rows = ui_view_teams(fixture.client(), &empty).await.unwrap();
    assert_eq!(
        rows[0].fields.get("members_with_roles"),
        Some(&JsonData::Object(BTreeMap::new()))
    );
    for relation in [
        "litellm_organization_table",
        "litellm_model_table",
        "object_permission",
        "projects",
    ] {
        assert_eq!(rows[0].fields.get(relation), Some(&JsonData::Null));
    }
    // a NULL required list is the empty list in the Prisma model FastAPI serializes
    for list_field in [
        "admins",
        "members",
        "models",
        "team_member_permissions",
        "access_group_ids",
        "policies",
        "default_team_member_models",
    ] {
        assert_eq!(
            rows[0].fields.get(list_field),
            Some(&JsonData::Array(Vec::new())),
            "{list_field}"
        );
    }
    assert!(
        serde_json::to_string(&rows[0])
            .unwrap()
            .contains("\"spend\":0.0")
    );
    // and a stored member comes back as stored, without a field the database never wrote
    let raw = UiParams {
        team_id: Some("raw".to_owned()),
        ..UiParams::default()
    };
    let rows = ui_view_teams(fixture.client(), &raw).await.unwrap();
    let Some(JsonData::Array(members)) = rows[0].fields.get("members_with_roles") else {
        panic!("a stored roster is a list");
    };
    assert_eq!(members.len(), 1);
    let JsonData::Object(member) = &members[0] else {
        panic!("a stored member is an object");
    };
    assert_eq!(
        member.get("user_id"),
        Some(&JsonData::String("u7".to_owned()))
    );
    assert_eq!(
        member.get("role"),
        Some(&JsonData::String("user".to_owned()))
    );
    assert!(!member.contains_key("user_email"));
    fixture.close().await;
}

#[tokio::test]
async fn ui_empty_filter_and_page() {
    let fixture = database(
        &[
            team_insert("t1", "one", None, &[], &[], "2024-01-01 00:00:00"),
            team_insert("t2", "two", None, &[], &[], "2024-01-02 00:00:00"),
            team_insert("t3", "three", None, &[], &[], "2024-01-03 00:00:00"),
        ]
        .concat(),
    )
    .await;
    // empty filters are falsy in LiteLLM and add no predicate
    let unfiltered = UiParams {
        team_id: Some(String::new()),
        team_alias: Some(String::new()),
        ..UiParams::default()
    };
    assert_eq!(
        ui_ids(&ui_view_teams(fixture.client(), &unfiltered).await.unwrap()),
        vec!["t3".to_owned(), "t2".to_owned(), "t1".to_owned()]
    );
    let second = UiParams {
        page: 2,
        page_size: 1,
        ..UiParams::default()
    };
    assert_eq!(
        ui_ids(&ui_view_teams(fixture.client(), &second).await.unwrap()),
        vec!["t2".to_owned()]
    );
    let beyond = UiParams {
        page: 9,
        page_size: 1,
        ..UiParams::default()
    };
    assert!(
        ui_view_teams(fixture.client(), &beyond)
            .await
            .unwrap()
            .is_empty()
    );
    // the page size zero the route rejects still asks for one row
    let guarded = UiParams {
        page_size: 0,
        ..UiParams::default()
    };
    assert_eq!(
        ui_view_teams(fixture.client(), &guarded)
            .await
            .unwrap()
            .len(),
        1
    );
    fixture.close().await;
}

#[tokio::test]
async fn ui_middleware_policy() {
    let fixture = database(&team_insert(
        "t1",
        "one",
        None,
        &[],
        &[],
        "2024-01-01 00:00:00",
    ))
    .await;
    // the ui route takes no caller and applies no local role check
    let rows = ui_view_teams(fixture.client(), &UiParams::default())
        .await
        .unwrap();
    assert_eq!(ui_ids(&rows), vec!["t1".to_owned()]);
    // the v2 route checks the same caller's scope itself
    let users = user_lookup(&fixture.store);
    let params = V2Params {
        user_id: Some("other".to_owned()),
        ..V2Params::default()
    };
    let denied = list_team_v2(&users, &regular("u1"), fixture.client(), &params)
        .await
        .unwrap_err();
    assert_eq!(denied.rejection().map(TeamListRejection::status), Some(401));
    fixture.close().await;
}

#[tokio::test]
async fn ui_query_error() {
    let fixture = database("").await;
    fixture.execute("DROP TABLE \"LiteLLM_TeamTable\";").await;
    let error = ui_view_teams(fixture.client(), &UiParams::default())
        .await
        .unwrap_err();
    assert!(matches!(error, UiError::Database(_)));
    assert!(format!("Error searching teams: {error}").contains("Error searching teams: "));
    fixture.close().await;
}
