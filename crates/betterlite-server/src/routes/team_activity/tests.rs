#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Query, State};
use axum::http::{Request, StatusCode, Uri};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_analytics::canonical_date::InvalidDateRange;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_contracts::{DailyActivityProxyReads as _, KeyMetadataRow};
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_activity::error::TeamActivityError;
use betterlite_server_management::team_activity::scope::{ApiKeyFilter, TeamDailyActivityScope};
use betterlite_server_management::team_request_contracts::spend::TeamUserSpendResponse;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use chrono::Utc;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::auth_context::testing::master_caller;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};
use crate::routes::{customer_read, organization_activity, tag_reads, user_activity};
use crate::state::ServerState;

use super::routed::Recovery;
use super::{
    DailyActivityQuery, SpendByUserParams, TeamActivityState, caller_auth, daily_page,
    daily_page_request, pages_error, routes, scope_ids, team_daily_activity, team_spend_by_user,
};

const SIDE_SPEND: &str = r#"
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('team-1', 'SIDE-team');
INSERT INTO "LiteLLM_DailyTeamSpend" (id, team_id, date, api_key, model, spend, prompt_tokens, completion_tokens, cache_read_input_tokens, api_requests, successful_requests, failed_requests, updated_at)
    VALUES ('SIDE-row', 'team-1', '2026-08-01', 'SIDE-key', NULL, 1.0, 10, 5, 0, 1, 1, 0, NOW());
"#;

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

// the api keys one daily page reports, which name the side that answered
async fn page_keys(state: &TeamActivityState, query: &DailyActivityQuery) -> Vec<String> {
    let caller = Extension(master_caller());
    let auth = caller_auth(Some(&caller)).expect("the master caller carries its key");
    let stores = state.database.as_ref().expect("the routed stores");
    let lookup = state.users.as_deref().expect("the user lookup");
    let page = Box::pin(daily_page(stores, lookup, auth, query))
        .await
        .expect("the daily page reads");
    page.results
        .iter()
        .flat_map(|day| day.breakdown.api_keys.keys().cloned())
        .collect()
}

fn daily_request(pair: &ReplicaPair) -> (TeamActivityState, DailyActivityQuery) {
    let server = state_over(&empty_config(), Some(pair.stores.clone()));
    let state = TeamActivityState {
        database: Some(pair.stores.clone()),
        users: server.auth_key_validation.user_lookup(&server, None),
    };
    let query = DailyActivityQuery {
        team_ids: Some("team-1".to_owned()),
        start_date: Some("2026-08-01".to_owned()),
        end_date: Some("2026-08-01".to_owned()),
        model: None,
        api_key_hash: None,
        page: None,
        page_size: None,
        exclude_team_ids: None,
    };
    (state, query)
}

#[tokio::test]
async fn team_activity_reads_the_replica() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_SPEND).await;
    let (state, query) = daily_request(&pair);
    assert_eq!(page_keys(&state, &query).await, ["replica-key"]);
    pair.degrade();
    assert_eq!(page_keys(&state, &query).await, ["writer-key"]);
    pair.close().await;
}

#[tokio::test]
async fn admin_daily_activity_needs_no_writer_connection() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_SPEND).await;
    let (state, query) = daily_request(&pair);
    pair.stores.writer.pool.as_ref().unwrap().close();
    let response = Box::pin(team_daily_activity(
        State(Arc::new(state)),
        Some(Extension(master_caller())),
        Query(query),
    ))
    .await
    .unwrap();
    assert_replica_page(response).await;
    pair.close().await;
}

#[rstest]
#[case::customer("customer", DailyActivityTable::Customer, customer_read::routes)]
#[case::organization(
    "organization",
    DailyActivityTable::Organization,
    organization_activity::routes
)]
#[case::tag("tag", DailyActivityTable::Tag, tag_reads::routes)]
#[case::user("user", DailyActivityTable::User, user_activity::routes)]
#[tokio::test]
async fn daily_activity_routes_serve_the_reader_during_a_writer_outage(
    #[case] entity: &str,
    #[case] table: DailyActivityTable,
    #[case] mount: fn(&Arc<ServerState>) -> Router,
) {
    let pair = ReplicaPair::open().await;
    let metadata = table.metadata();
    pair.seed(&format!(
        r#"INSERT INTO "{}" (id, "{}", date, api_key, model, api_requests, successful_requests, updated_at)
           VALUES ('row', 'entity', '2026-08-01', 'SIDE-key', 'gpt-4o', 1, 1, NOW())"#,
        metadata.relation, metadata.entity_field
    )).await;
    pair.stores.writer.pool.as_ref().unwrap().close();
    assert_replica_page(activity_response(&pair, entity, mount).await).await;
    pair.close().await;
}

async fn activity_response(
    pair: &ReplicaPair,
    entity: &str,
    mount: fn(&Arc<ServerState>) -> Router,
) -> Response {
    let server = state_over(&empty_config(), Some(pair.stores.clone()));
    let app = mount(&server);
    let request = Request::get(format!(
        "/{entity}/daily/activity?start_date=2026-08-01&end_date=2026-08-01"
    ))
    .extension(master_caller())
    .extension(server)
    .body(Body::empty())
    .unwrap();
    app.oneshot(request).await.unwrap()
}

async fn assert_replica_page(response: Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let page: DailySpendPage = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(page.metadata.total_api_requests, 1);
    let day = page.results.first().unwrap();
    assert!(day.breakdown.api_keys.contains_key("replica-key"));
}

async fn seed_recovery(pair: &ReplicaPair, table: DailyActivityTable) {
    pair.seed(
        r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email) VALUES ('owner', 'SIDE@example.org')"#,
    )
    .await;
    let metadata = table.metadata();
    pair.stores.reader.session().await.unwrap().batch_execute(&format!(
        r#"INSERT INTO "{}" (id, "{}", date, api_key, model, api_requests, successful_requests, updated_at)
           VALUES ('page', 'entity', '2026-08-01', repeat('a', 64), 'gpt-4o', 1, 1, NOW())"#,
        metadata.relation, metadata.entity_field
    )).await.unwrap();
    pair.stores.writer.session().await.unwrap().batch_execute(
        r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, call_type, api_key, "startTime", "endTime", metadata)
           VALUES ('log', 'completion', repeat('a', 64), '2026-08-01', '2026-08-01', '{"user_api_key_alias":"writer-alias"}');
           INSERT INTO "LiteLLM_DailyUserSpend" (id, user_id, date, api_key, model, updated_at)
           VALUES ('history', 'owner', '2026-07-01', repeat('a', 64), '', NOW())"#,
    ).await.unwrap();
}

#[rstest]
#[case::team("team", DailyActivityTable::Team, routes)]
#[case::customer("customer", DailyActivityTable::Customer, customer_read::routes)]
#[case::organization(
    "organization",
    DailyActivityTable::Organization,
    organization_activity::routes
)]
#[case::tag("tag", DailyActivityTable::Tag, tag_reads::routes)]
#[case::user("user", DailyActivityTable::User, user_activity::routes)]
#[tokio::test]
async fn replica_page_recovers_alias_and_owner_on_writer(
    #[case] entity: &str,
    #[case] table: DailyActivityTable,
    #[case] mount: fn(&Arc<ServerState>) -> Router,
) {
    let pair = ReplicaPair::open().await;
    seed_recovery(&pair, table).await;
    let response = activity_response(&pair, entity, mount).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let page: DailySpendPage = serde_json::from_slice(&bytes).unwrap();
    let keys = &page.results.first().unwrap().breakdown.api_keys;
    let metadata = &keys.get(&"a".repeat(64)).unwrap().metadata;
    assert_eq!(metadata.key_alias.as_deref(), Some("writer-alias"));
    assert_eq!(metadata.user_id.as_deref(), Some("owner"));
    assert_eq!(metadata.user_email.as_deref(), Some("replica@example.org"));
    assert_eq!(metadata.key_exists, Some(false));
    pair.close().await;
}

#[tokio::test]
async fn resolved_key_fields_and_tags_survive_daily_recovery() {
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let recovery = Recovery {
        stores: &stores,
        history: SpendLogHistory::default(),
    };
    let key = "stored".to_owned();
    let row = KeyMetadataRow {
        api_key: key.clone(),
        key_alias: Some("alias".to_owned()),
        team_id: Some("team".to_owned()),
        user_id: Some("user".to_owned()),
        user_email: Some("user@example.org".to_owned()),
        key_exists: true,
        tags: vec!["tag".to_owned()],
    };
    let resolved = BTreeMap::from([(key.clone(), row)]);
    let result = recovery
        .recover_key_metadata(resolved.clone(), &BTreeSet::from([key]), None)
        .await;
    assert_eq!(result, resolved);
}

const TOKEN_HISTORY: &str = r#"
    INSERT INTO "LiteLLM_UserTable" (user_id, user_email) VALUES ('member', 'SIDE@example.org');
    INSERT INTO "LiteLLM_VerificationToken" (token, key_alias, metadata)
    VALUES ('token', 'SIDE-alias', '{"tags":["active"]}');
    INSERT INTO "LiteLLM_DeletedVerificationToken" (id, token, user_id, key_alias)
    VALUES ('old', 'deleted', '', 'SIDE-old');
    INSERT INTO "LiteLLM_DailyUserSpend" (id, user_id, date, api_key, model, updated_at)
    VALUES ('active', 'wrong', '2026-07-01', 'token', '', NOW()),
           ('old', 'SIDE-owner', '2026-07-01', 'deleted', '', NOW()),
           ('cli', 'wrong', '2026-07-01', 'cli-session-member', '', NOW());
"#;

#[tokio::test]
async fn token_and_session_recovery_follow_live_reader_health() {
    let pair = ReplicaPair::open().await;
    pair.seed(TOKEN_HISTORY).await;
    let repository = DailyActivityRepository {
        database: pair.stores.clone(),
        proxy_reads: Recovery {
            stores: &pair.stores,
            history: SpendLogHistory::default(),
        },
        clock: Utc::now,
    };
    let digest = hash_token("token");
    let session = "cli-session-member";
    let keys = BTreeSet::from(["token", session, digest.as_str(), "deleted"].map(str::to_owned));
    let replica = repository.key_metadata(&keys, None).await.unwrap();
    assert_eq!(replica["token"].tags, ["active"]);
    assert!(replica["token"].key_exists);
    assert!(replica["token"].user_id.is_none());
    assert_eq!(replica["deleted"].key_alias.as_deref(), Some("replica-old"));
    assert_eq!(replica["deleted"].user_id.as_deref(), Some("writer-owner"));
    assert_eq!(replica[&digest].key_alias.as_deref(), Some("replica-alias"));
    assert_eq!(replica[session].user_id.as_deref(), Some("member"));
    assert_eq!(
        replica[session].user_email.as_deref(),
        Some("replica@example.org")
    );
    pair.degrade();
    let writer = repository.key_metadata(&keys, None).await.unwrap();
    assert_eq!(writer[&digest].key_alias.as_deref(), Some("writer-alias"));
    assert_eq!(
        writer[session].user_email.as_deref(),
        Some("writer@example.org")
    );
    pair.close().await;
}

async fn spend_row(state: &Arc<TeamActivityState>) -> (String, Option<String>) {
    let query = SpendByUserParams {
        team_ids: Some("team-1".to_owned()),
        start_date: Some("2026-08-01".to_owned()),
        end_date: Some("2026-08-01".to_owned()),
    };
    let response = Box::pin(team_spend_by_user(
        State(Arc::clone(state)),
        Some(Extension(master_caller())),
        Query(query),
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: TeamUserSpendResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.results.len(), 1);
    let row = body.results.into_iter().next().unwrap();
    (row.user_id, row.team_alias)
}

#[tokio::test]
async fn spend_by_user_reads_logs_and_team_from_the_same_side() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_SPEND).await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_SpendLogs"
           (request_id, call_type, "user", team_id, "startTime", "endTime", spend,
            prompt_tokens, completion_tokens, total_tokens)
           VALUES ('request', 'completion', 'SIDE-user', 'team-1', '2026-08-01', '2026-08-01', 1, 2, 1, 3)"#,
    )
    .await;
    let server = state_over(&empty_config(), Some(pair.stores.clone()));
    let state = Arc::new(TeamActivityState {
        database: Some(pair.stores.clone()),
        users: server.auth_key_validation.user_lookup(&server, None),
    });
    assert_eq!(
        spend_row(&state).await,
        ("replica-user".to_owned(), Some("replica-team".to_owned()))
    );
    pair.degrade();
    assert_eq!(
        spend_row(&state).await,
        ("writer-user".to_owned(), Some("writer-team".to_owned()))
    );
    pair.close().await;
}
