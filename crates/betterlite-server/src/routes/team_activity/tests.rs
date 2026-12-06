#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Query, State};
use axum::http::{StatusCode, Uri};
use betterlite_analytics::canonical_date::InvalidDateRange;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_server_management::team_activity::error::TeamActivityError;
use betterlite_server_management::team_activity::scope::{ApiKeyFilter, TeamDailyActivityScope};
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;

use crate::auth_context::testing::master_caller;

use super::{
    DailyActivityQuery, SpendByUserParams, TeamActivityState, caller_auth, daily_page_request,
    pages_error, scope_ids, team_daily_activity, team_spend_by_user,
};

#[test]
fn caller_auth_reads_the_source_key_of_a_caller() {
    assert!(caller_auth(Some(&Extension(master_caller()))).is_some());
    assert!(caller_auth(None).is_none());
}

#[test]
fn daily_activity_query_reads_the_wire_api_key() {
    let uri: Uri = "/team/daily/activity?api_key=hashed".parse().unwrap();
    let Query(query) = Query::<DailyActivityQuery>::try_from_uri(&uri).unwrap();
    assert_eq!(query.api_key_hash.as_deref(), Some("hashed"));
}

#[tokio::test]
async fn daily_activity_refuses_a_request_without_a_caller() {
    let state = State(Arc::new(TeamActivityState {
        database: None,
        users: None,
    }));
    let response = Box::pin(team_daily_activity(
        state,
        None,
        Query(DailyActivityQuery::default()),
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn spend_by_user_refuses_a_request_without_a_caller() {
    let state = State(Arc::new(TeamActivityState {
        database: None,
        users: None,
    }));
    let response = Box::pin(team_spend_by_user(
        state,
        None,
        Query(SpendByUserParams::default()),
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn daily_activity_checks_the_database_before_the_scope() {
    let state = State(Arc::new(TeamActivityState {
        database: None,
        users: None,
    }));
    let error = Box::pin(team_daily_activity(
        state,
        Some(Extension(master_caller())),
        Query(DailyActivityQuery::default()),
    ))
    .await
    .unwrap_err();
    assert_eq!(error, TeamActivityError::database_not_connected());
}

#[tokio::test]
async fn spend_by_user_checks_the_database_before_the_dates() {
    let state = State(Arc::new(TeamActivityState {
        database: None,
        users: None,
    }));
    let error = Box::pin(team_spend_by_user(
        state,
        Some(Extension(master_caller())),
        Query(SpendByUserParams::default()),
    ))
    .await
    .unwrap_err();
    assert_eq!(error, TeamActivityError::database_not_connected());
}

#[test]
fn daily_page_request_forwards_the_filters() {
    let scope = TeamDailyActivityScope {
        team_ids: Some(vec!["team-red".to_owned()]),
        exclude_team_ids: Some(vec!["team-blue".to_owned()]),
        team_alias_metadata: BTreeMap::new(),
        api_key_filter: Some(ApiKeyFilter::Many(Vec::new())),
    };
    let query = DailyActivityQuery {
        team_ids: Some("team-red".to_owned()),
        start_date: Some("2023-01-01".to_owned()),
        end_date: Some("2025-02-04".to_owned()),
        model: Some("gpt-4".to_owned()),
        api_key_hash: Some("k".to_owned()),
        page: Some(2),
        page_size: Some(25),
        exclude_team_ids: Some("team-blue".to_owned()),
    };
    let request = daily_page_request(&scope, &query);
    assert_eq!(request.table, DailyActivityTable::Team);
    assert_eq!(request.entity_id_field, "team_id");
    assert_eq!(
        request.entity_id,
        Some(ScopeIds::Many(vec!["team-red".to_owned()]))
    );
    assert_eq!(request.exclude_entity_ids, vec!["team-blue".to_owned()]);
    assert_eq!(request.api_key, Some(ScopeIds::Many(Vec::new())));
    assert_eq!(request.start_date, Some("2023-01-01"));
    assert_eq!(request.end_date, Some("2025-02-04"));
    assert_eq!(request.model, Some("gpt-4"));
    assert_eq!(request.page, 2);
    assert_eq!(request.page_size, 25);
    assert_eq!(request.entity_metadata, Some(&scope.team_alias_metadata));
}

#[test]
fn daily_page_request_defaults_missing_filters() {
    let scope = TeamDailyActivityScope {
        team_ids: None,
        exclude_team_ids: None,
        team_alias_metadata: BTreeMap::new(),
        api_key_filter: None,
    };
    let query = DailyActivityQuery::default();
    let defaults = daily_page_request(&scope, &query);
    assert_eq!(defaults.page, 1);
    assert_eq!(defaults.page_size, 10);
    assert!(defaults.start_date.is_none());
    assert!(defaults.end_date.is_none());
    assert!(defaults.entity_id.is_none());
    assert!(defaults.exclude_entity_ids.is_empty());
    assert!(defaults.api_key.is_none());
    assert!(!defaults.include_current_utc_day);
    assert!(defaults.timezone_offset_minutes.is_none());
}

#[test]
fn scope_ids_keeps_both_filter_shapes() {
    assert_eq!(
        scope_ids(&ApiKeyFilter::One("k".to_owned())),
        ScopeIds::One("k".to_owned())
    );
    assert_eq!(
        scope_ids(&ApiKeyFilter::Many(vec!["a".to_owned()])),
        ScopeIds::Many(vec!["a".to_owned()])
    );
}

#[test]
fn pages_error_keeps_a_date_range_as_the_400_detail() {
    let error = pages_error(PagesError::DateRange(InvalidDateRange {
        reason: "Please provide start_date and end_date".to_owned(),
    }));
    assert_eq!(
        error,
        TeamActivityError::BadRequest {
            message: "Please provide start_date and end_date".to_owned()
        }
    );
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
}

#[test]
fn pages_error_wraps_other_failures_under_the_analytics_message() {
    let error = pages_error(PagesError::TaskMissing);
    assert_eq!(
        error,
        TeamActivityError::Internal {
            message: format!("Failed to fetch analytics: {}", PagesError::TaskMissing)
        }
    );
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
}
