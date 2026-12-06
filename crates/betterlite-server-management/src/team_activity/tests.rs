#![cfg(test)]

mod support;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::team_activity::date_range::{
    SpendByUserQuery, aggregated_date_range_error, validate_spend_by_user,
};
use crate::team_activity::error::TeamActivityError;
use crate::team_activity::reads::find_teams;
use crate::team_activity::scope::{
    ApiKeyFilter, TeamDailyActivityScope, TeamScopeRequest, resolve_team_activity_scope,
    team_alias_metadata,
};
use crate::team_activity::spend::{
    read_team_user_spend, spend_rows_response, team_alias_or_none, team_user_spend_response,
};
use crate::team_request_contracts::spend::TeamUserSpendResponse;

use support::{
    Fixture, SpendRow, auth, database, lookup, permission_update, roster_update, spend_insert,
    spend_insert_basic, team_insert, team_insert_without_alias, token_insert, user_insert,
};

async fn scope_of(
    fixture: &Fixture,
    users: &UserLookup,
    caller: &UserAPIKeyAuth,
    team_ids: Option<&str>,
    exclude_team_ids: Option<&str>,
    api_key_hash: Option<&str>,
) -> Result<TeamDailyActivityScope, TeamActivityError> {
    resolve_team_activity_scope(
        users,
        caller,
        Some(fixture.client()),
        TeamScopeRequest {
            team_ids,
            exclude_team_ids,
            api_key_hash,
        },
    )
    .await
}

fn key_tokens(filter: Option<ApiKeyFilter>) -> Vec<String> {
    match filter {
        Some(ApiKeyFilter::One(key)) => vec![key],
        Some(ApiKeyFilter::Many(keys)) => {
            let mut sorted = keys;
            sorted.sort();
            sorted
        }
        None => Vec::new(),
    }
}

fn member_caller(user_id: &str) -> UserAPIKeyAuth {
    auth(&format!(
        r#"{{"user_id":"{user_id}","user_role":"internal_user"}}"#
    ))
}

fn admin_caller() -> UserAPIKeyAuth {
    auth(r#"{"user_id":"root","user_role":"proxy_admin"}"#)
}

#[tokio::test]
async fn raw_comma_filters() {
    let seed = [
        user_insert("dave", &["team-red"]),
        team_insert("team-red", "Red", &[]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = member_caller("dave");

    let error = scope_of(&fixture, &users, &caller, Some("team-red,"), None, None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        TeamActivityError::TeamMembership {
            team_id: String::new()
        }
    );
    assert_eq!(error.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(
        error.to_string(),
        "User does not belong to Team= . Call `/user/info` to see user's teams"
    );
    fixture.close().await;
}

#[tokio::test]
async fn admin_view_all() {
    let seed = [
        team_insert("team-red", "Red", &[]),
        team_insert("team-blue", "Blue", &[]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = admin_caller();

    let scope = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap();
    assert_eq!(scope.team_ids, None);
    assert_eq!(scope.exclude_team_ids, None);
    assert_eq!(scope.api_key_filter, None);
    assert_eq!(scope.team_alias_metadata.len(), 2);
    assert_eq!(
        scope
            .team_alias_metadata
            .get("team-red")
            .unwrap()
            .get("team_alias"),
        Some(&Json::Text("Red".to_owned()))
    );
    assert_eq!(
        scope
            .team_alias_metadata
            .get("team-blue")
            .unwrap()
            .get("team_alias"),
        Some(&Json::Text("Blue".to_owned()))
    );
    fixture.close().await;
}

#[tokio::test]
async fn missing_user() {
    let fixture = database("").await;
    let users = lookup(&fixture.store);
    let caller = member_caller("ghost");

    let error = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        TeamActivityError::UserNotFound {
            user_id: "ghost".to_owned()
        }
    );
    assert_eq!(error.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(error.to_string(), "User= ghost not found");
    fixture.close().await;
}

#[tokio::test]
async fn explicit_membership_404() {
    let seed = [
        user_insert("bob", &["team-red"]),
        team_insert("team-red", "Red", &[]),
        team_insert("team-blue", "Blue", &[]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = member_caller("bob");

    let error = scope_of(&fixture, &users, &caller, Some("team-blue"), None, None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        TeamActivityError::TeamMembership {
            team_id: "team-blue".to_owned()
        }
    );
    assert_eq!(
        error.to_string(),
        "User does not belong to Team= team-blue. Call `/user/info` to see user's teams"
    );
    fixture.close().await;
}

#[tokio::test]
async fn all_teams_must_allow_full_view() {
    let seed = [
        user_insert("carol", &["team-red", "team-blue"]),
        team_insert("team-red", "Red", &[("carol", "admin")]),
        team_insert("team-blue", "Blue", &[("carol", "user")]),
        token_insert("k-carol-1", "carol", "team-red"),
        token_insert("k-carol-2", "carol", "team-blue"),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = member_caller("carol");

    let scope = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        key_tokens(scope.api_key_filter),
        vec!["k-carol-1".to_owned(), "k-carol-2".to_owned()]
    );

    fixture
        .execute(&permission_update("team-blue", "/team/daily/activity"))
        .await;
    let permitted = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap();
    assert_eq!(permitted.api_key_filter, None);

    fixture
        .execute("UPDATE \"LiteLLM_TeamTable\" SET team_member_permissions = ARRAY[]::text[]")
        .await;
    fixture
        .execute(&roster_update("team-red", &[("carol", "user")]))
        .await;
    fixture
        .execute(&roster_update("team-blue", &[("carol", "admin")]))
        .await;
    let one_team_only = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        key_tokens(one_team_only.api_key_filter),
        vec!["k-carol-1".to_owned(), "k-carol-2".to_owned()]
    );
    fixture.close().await;
}

#[tokio::test]
async fn own_keys_and_empty_keys() {
    let seed = [
        user_insert("dave", &["team-red"]),
        team_insert("team-red", "Red", &[("dave", "user")]),
        token_insert("k-dave", "dave", "team-red"),
        user_insert("eve", &["team-blue"]),
        team_insert("team-blue", "Blue", &[("eve", "user")]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);

    let dave = member_caller("dave");
    let own = scope_of(&fixture, &users, &dave, Some("team-red"), None, None)
        .await
        .unwrap();
    assert_eq!(
        own.api_key_filter,
        Some(ApiKeyFilter::Many(vec!["k-dave".to_owned()]))
    );

    let eve = member_caller("eve");
    let empty = scope_of(&fixture, &users, &eve, Some("team-blue"), None, None)
        .await
        .unwrap();
    assert_eq!(empty.api_key_filter, Some(ApiKeyFilter::Many(Vec::new())));
    fixture.close().await;
}

#[tokio::test]
async fn requested_key_intersection() {
    let seed = [
        user_insert("erin", &["team-red"]),
        team_insert("team-red", "Red", &[("erin", "user")]),
        token_insert("k-erin", "erin", "team-red"),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = member_caller("erin");

    let foreign = scope_of(
        &fixture,
        &users,
        &caller,
        Some("team-red"),
        None,
        Some("k-bob"),
    )
    .await
    .unwrap();
    assert_eq!(foreign.api_key_filter, Some(ApiKeyFilter::Many(Vec::new())));

    let allowed = scope_of(
        &fixture,
        &users,
        &caller,
        Some("team-red"),
        None,
        Some("k-erin"),
    )
    .await
    .unwrap();
    assert_eq!(
        allowed.api_key_filter,
        Some(ApiKeyFilter::One("k-erin".to_owned()))
    );

    let falsey = scope_of(&fixture, &users, &caller, Some("team-red"), None, Some(""))
        .await
        .unwrap();
    assert_eq!(
        falsey.api_key_filter,
        Some(ApiKeyFilter::Many(vec!["k-erin".to_owned()]))
    );

    let admin = admin_caller();
    let unchanged = scope_of(&fixture, &users, &admin, None, None, Some("anything"))
        .await
        .unwrap();
    assert_eq!(
        unchanged.api_key_filter,
        Some(ApiKeyFilter::One("anything".to_owned()))
    );
    fixture.close().await;
}

#[tokio::test]
async fn empty_or_missing_team_rows() {
    let seed = [
        team_insert("team-red", "Red", &[]),
        team_insert_without_alias("team-blue"),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = admin_caller();

    let scope = scope_of(&fixture, &users, &caller, Some("team-ghost"), None, None)
        .await
        .unwrap();
    assert_eq!(scope.team_ids, Some(vec!["team-ghost".to_owned()]));
    assert!(scope.team_alias_metadata.is_empty());

    let unfiltered = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap();
    assert_eq!(unfiltered.team_alias_metadata.len(), 2);
    assert_eq!(
        unfiltered
            .team_alias_metadata
            .get("team-blue")
            .unwrap()
            .get("team_alias"),
        Some(&Json::Null)
    );
    fixture.close().await;
}

#[tokio::test]
async fn empty_team_filter_reads_every_team() {
    let seed = [
        team_insert("team-red", "Red", &[]),
        team_insert("team-blue", "Blue", &[]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let empty: Vec<String> = Vec::new();

    let teams = find_teams(Some(fixture.client()), Some(empty.as_slice()))
        .await
        .unwrap();
    assert_eq!(teams.len(), 2);
    fixture.close().await;
}

#[tokio::test]
async fn no_teams_keeps_the_unrestricted_key_list() {
    let seed = [
        user_insert("nora", &[]),
        team_insert("team-red", "Red", &[]),
        team_insert("team-blue", "Blue", &[]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = member_caller("nora");

    let scope = scope_of(&fixture, &users, &caller, None, None, None)
        .await
        .unwrap();
    assert_eq!(scope.team_ids, Some(Vec::new()));
    assert_eq!(scope.api_key_filter, None);
    fixture.close().await;
}

#[tokio::test]
async fn daily_defaults_and_forwarded_scope() {
    let seed = [
        team_insert("team-red", "Red", &[]),
        team_insert("team-blue", "Blue", &[]),
    ]
    .concat();
    let fixture = database(&seed).await;
    let users = lookup(&fixture.store);
    let caller = admin_caller();

    let scope = scope_of(
        &fixture,
        &users,
        &caller,
        Some("team-red,,team-blue"),
        Some("team-blue,"),
        Some("k-requested"),
    )
    .await
    .unwrap();
    assert_eq!(
        scope.team_ids,
        Some(vec![
            "team-red".to_owned(),
            String::new(),
            "team-blue".to_owned()
        ])
    );
    assert_eq!(
        scope.exclude_team_ids,
        Some(vec!["team-blue".to_owned(), String::new()])
    );
    assert_eq!(
        scope.api_key_filter,
        Some(ApiKeyFilter::One("k-requested".to_owned()))
    );
    fixture.close().await;
}

#[test]
fn daily_dependency_errors() {
    let error = TeamActivityError::database_not_connected();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error.to_string(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn dates_before_team_scope() {
    let error = validate_spend_by_user(SpendByUserQuery {
        team_ids: None,
        start_date: None,
        end_date: None,
    })
    .unwrap_err();
    assert_eq!(
        error,
        TeamActivityError::BadRequest {
            message: "Please provide start_date and end_date".to_owned()
        }
    );
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);

    let missing_teams = validate_spend_by_user(SpendByUserQuery {
        team_ids: Some(""),
        start_date: Some("2024-01-01"),
        end_date: Some("2024-01-02"),
    })
    .unwrap_err();
    assert_eq!(
        missing_teams,
        TeamActivityError::BadRequest {
            message: "Please provide team_ids".to_owned()
        }
    );

    let validated = validate_spend_by_user(SpendByUserQuery {
        team_ids: Some("team-red,team-blue"),
        start_date: Some("2024-01-01"),
        end_date: Some("2024-01-02"),
    })
    .unwrap();
    assert_eq!(validated.team_ids, "team-red,team-blue");
    assert_eq!(validated.start_date, "2024-01-01");
    assert_eq!(validated.end_date, "2024-01-02");
}

#[test]
fn canonical_dates_and_400_boundary() {
    let missing = aggregated_date_range_error(Some("2024-01-01"), None).unwrap_err();
    assert_eq!(
        missing,
        TeamActivityError::BadRequest {
            message: "Please provide start_date and end_date".to_owned()
        }
    );

    let malformed = aggregated_date_range_error(Some("2024-1-01"), Some("2024-01-02")).unwrap_err();
    assert_eq!(
        malformed,
        TeamActivityError::BadRequest {
            message: "start_date and end_date must be valid YYYY-MM-DD dates".to_owned()
        }
    );

    let reversed = aggregated_date_range_error(Some("2024-01-02"), Some("2024-01-01")).unwrap_err();
    assert_eq!(
        reversed,
        TeamActivityError::BadRequest {
            message: "end_date must be on or after start_date".to_owned()
        }
    );

    aggregated_date_range_error(Some("2024-01-10"), Some("2024-01-10")).unwrap();
    aggregated_date_range_error(Some("2024-01-01"), Some("2025-02-04")).unwrap();
    let too_wide = aggregated_date_range_error(Some("2024-01-01"), Some("2025-02-05")).unwrap_err();
    assert_eq!(
        too_wide,
        TeamActivityError::BadRequest {
            message: "Date range must be at most 400 days".to_owned()
        }
    );
    assert_eq!(too_wide.status_code(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn spend_timestamp_edges() {
    let seed = [
        spend_insert(&SpendRow {
            request_id: "r-out-before",
            moment: "2024-01-09 23:59:59",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "10.0",
            prompt_tokens: 1,
            completion_tokens: 1,
        }),
        spend_insert(&SpendRow {
            request_id: "r-start",
            moment: "2024-01-10 00:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "1.5",
            prompt_tokens: 10,
            completion_tokens: 20,
        }),
        spend_insert(&SpendRow {
            request_id: "r-end",
            moment: "2024-01-10 23:59:59",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "2.5",
            prompt_tokens: 30,
            completion_tokens: 40,
        }),
        spend_insert(&SpendRow {
            request_id: "r-out-after",
            moment: "2024-01-11 00:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "10.0",
            prompt_tokens: 1,
            completion_tokens: 1,
        }),
    ]
    .concat();
    let fixture = database(&seed).await;

    let rows = read_team_user_spend(
        &fixture.store,
        "2024-01-10",
        "2024-01-10",
        &["team-red".to_owned()],
        None,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].spend, Decimal::from(4_i64));
    assert_eq!(rows[0].prompt_tokens, 40);
    assert_eq!(rows[0].completion_tokens, 60);
    assert_eq!(rows[0].total_tokens, 100);
    assert_eq!(rows[0].api_requests, 2);
    fixture.close().await;
}

#[tokio::test]
async fn deleted_user_left_join() {
    let seed = [
        spend_insert(&SpendRow {
            request_id: "r-deleted",
            moment: "2024-01-10 12:00:00",
            user: Some("deleted-user"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "1.0",
            prompt_tokens: 1,
            completion_tokens: 1,
        }),
        spend_insert(&SpendRow {
            request_id: "r-null",
            moment: "2024-01-10 12:00:00",
            user: None,
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "2.0",
            prompt_tokens: 2,
            completion_tokens: 2,
        }),
    ]
    .concat();
    let fixture = database(&seed).await;

    let rows = read_team_user_spend(
        &fixture.store,
        "2024-01-10",
        "2024-01-10",
        &["team-red".to_owned()],
        None,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].user_id, None);
    assert_eq!(rows[0].user_email, None);
    assert_eq!(rows[0].user_alias, None);
    assert_eq!(rows[1].user_id, Some("deleted-user".to_owned()));

    let mut fields = IndexMap::new();
    fields.insert("team_alias".to_owned(), Json::Text("Red".to_owned()));
    let mut metadata = BTreeMap::new();
    metadata.insert("team-red".to_owned(), fields);
    let response = spend_rows_response(&metadata, "2024-01-10", "2024-01-10", &rows);
    assert_eq!(response.results[0].user_id, "");
    assert_eq!(response.results[0].team_alias, Some("Red".to_owned()));
    assert_eq!(team_alias_or_none(None), None);
    fixture.close().await;
}

#[tokio::test]
async fn failure_status_counts() {
    let seed = [
        spend_insert(&SpendRow {
            request_id: "r-failure",
            moment: "2024-01-10 10:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("failure"),
            api_key: "",
            spend: "1.0",
            prompt_tokens: 1,
            completion_tokens: 1,
        }),
        spend_insert(&SpendRow {
            request_id: "r-success",
            moment: "2024-01-10 11:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend: "2.0",
            prompt_tokens: 2,
            completion_tokens: 2,
        }),
        spend_insert(&SpendRow {
            request_id: "r-null-status",
            moment: "2024-01-10 12:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: None,
            api_key: "",
            spend: "3.0",
            prompt_tokens: 3,
            completion_tokens: 3,
        }),
    ]
    .concat();
    let fixture = database(&seed).await;

    let rows = read_team_user_spend(
        &fixture.store,
        "2024-01-10",
        "2024-01-10",
        &["team-red".to_owned()],
        None,
    )
    .await
    .unwrap();
    assert_eq!(rows[0].api_requests, 3);
    assert_eq!(rows[0].successful_requests, 2);
    assert_eq!(rows[0].failed_requests, 1);
    assert_eq!(rows[0].spend, Decimal::from(6_i64));
    fixture.close().await;
}

#[tokio::test]
async fn user_restriction_not_key_filter() {
    let seed = [
        spend_insert(&SpendRow {
            request_id: "r-alice-own-key",
            moment: "2024-01-10 10:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "hash-alice",
            spend: "1.0",
            prompt_tokens: 1,
            completion_tokens: 1,
        }),
        spend_insert(&SpendRow {
            request_id: "r-alice-other-key",
            moment: "2024-01-10 11:00:00",
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "hash-bob",
            spend: "2.0",
            prompt_tokens: 2,
            completion_tokens: 2,
        }),
        spend_insert(&SpendRow {
            request_id: "r-bob",
            moment: "2024-01-10 12:00:00",
            user: Some("bob"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "hash-bob",
            spend: "4.0",
            prompt_tokens: 4,
            completion_tokens: 4,
        }),
    ]
    .concat();
    let fixture = database(&seed).await;

    let rows = read_team_user_spend(
        &fixture.store,
        "2024-01-10",
        "2024-01-10",
        &["team-red".to_owned()],
        Some("alice"),
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_id, Some("alice".to_owned()));
    assert_eq!(rows[0].spend, Decimal::from(3_i64));
    assert_eq!(rows[0].api_requests, 2);
    fixture.close().await;
}

#[tokio::test]
async fn deterministic_spend_order() {
    let seed = [
        spend_insert_basic("r-blue-alice", "alice", "team-blue", "5.0"),
        spend_insert_basic("r-blue-carol", "carol", "team-blue", "5.0"),
        spend_insert_basic("r-red-bob", "bob", "team-red", "5.0"),
        spend_insert_basic("r-blue-bob", "bob", "team-blue", "2.0"),
        spend_insert_basic("r-red-alice", "alice", "team-red", "1.0"),
    ]
    .concat();
    let fixture = database(&seed).await;

    let rows = read_team_user_spend(
        &fixture.store,
        "2024-01-10",
        "2024-01-10",
        &["team-blue".to_owned(), "team-red".to_owned()],
        None,
    )
    .await
    .unwrap();
    let ordered: Vec<(&str, Option<&str>)> = rows
        .iter()
        .map(|row| (row.team_id.as_str(), row.user_id.as_deref()))
        .collect();
    assert_eq!(
        ordered,
        vec![
            ("team-blue", Some("alice")),
            ("team-blue", Some("carol")),
            ("team-red", Some("bob")),
            ("team-blue", Some("bob")),
            ("team-red", Some("alice")),
        ]
    );
    fixture.close().await;
}

#[rstest]
#[case::missing(None)]
#[case::empty(Some(Vec::new()))]
#[tokio::test]
async fn empty_scoped_spend(#[case] team_ids: Option<Vec<String>>) {
    let store = PostgresStore { pool: None };
    let scope = TeamDailyActivityScope {
        team_ids,
        exclude_team_ids: None,
        team_alias_metadata: team_alias_metadata(&[]),
        api_key_filter: Some(ApiKeyFilter::Many(Vec::new())),
    };
    let response = team_user_spend_response(&store, &scope, "2024-01-01", "2024-01-31", "alice")
        .await
        .unwrap();
    assert_eq!(
        response,
        TeamUserSpendResponse {
            start_date: "2024-01-01".to_owned(),
            end_date: "2024-01-31".to_owned(),
            results: Vec::new(),
        }
    );
}
