#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use betterlite_analytics::canonical_date::{InvalidDateRange, ScopeDenial, ScopeDenied};
use betterlite_analytics::daily_metrics::{KeyMetadata, SpendMetrics};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_contracts::{DailyActivityScope, DailyActivityScopeInput};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_server_base::management_rbac::{FeatureAccessError, FeatureName};
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;
use betterlite_server_management::tag_reads::error::TagReadError;
use betterlite_server_mcp::agent_daily_activity::error::AgentActivityError;
use rstest::rstest;

use crate::daily_activity::recovery::support::{Database, close, database, insert_daily_spend};
use crate::daily_activity_entities::testing::{DisabledAgents, user_lookup};
use crate::daily_activity_entities::{EntityScopeContext, EntityScopeError, resolve_entity_scope};
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::Entity;

use super::dependencies::{DailyActivityDependencies, daily_activity_dependencies};
use super::scope::{date_range_error, resolved_scope};
use super::{DailyActivityKeySearchResponse, DailyActivityScopeError, KeyActivityRow};

const SPEND_ZERO: &str = concat!(
    r#"{"spend":0.0,"flat_cost":0.0,"prompt_tokens":0,"completion_tokens":0,"#,
    r#""cache_read_input_tokens":0,"cache_creation_input_tokens":0,"compression_saved_tokens":0,"#,
    r#""compression_savings_spend":0.0,"prompt_caching_savings_spend":0.0,"#,
    r#""gateway_injected_caching_savings_spend":0.0,"autorouter_savings_spend":0.0,"#,
    r#""total_tokens":0,"successful_requests":0,"failed_requests":0,"api_requests":0,"#,
    r#""total_response_time_ms":0,"timed_requests":0}"#
);

const SPEND_VALUES: &str = concat!(
    r#"{"spend":1.25,"flat_cost":0.5,"prompt_tokens":10,"completion_tokens":20,"#,
    r#""cache_read_input_tokens":3,"cache_creation_input_tokens":4,"#,
    r#""compression_saved_tokens":5,"compression_savings_spend":0.1,"#,
    r#""prompt_caching_savings_spend":0.2,"#,
    r#""gateway_injected_caching_savings_spend":0.3,"#,
    r#""autorouter_savings_spend":0.4,"total_tokens":30,"#,
    r#""successful_requests":2,"failed_requests":1,"api_requests":3,"#,
    r#""total_response_time_ms":900,"timed_requests":2}"#
);

const KEY_METADATA_NULLS: &str = concat!(
    r#"{"key_alias":null,"team_id":null,"user_id":null,"user_email":null,"#,
    r#""key_exists":null}"#
);

fn auth(user_id: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("user_id"),
        JsonData::String(user_id.to_owned()),
    );
    fields.insert(
        String::from("user_role"),
        JsonData::String(String::from("internal_user")),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

const fn context<'caller>(
    auth: &'caller UserAPIKeyAuth,
    lookup: &'caller UserLookup,
) -> EntityScopeContext<'caller, DisabledAgents> {
    EntityScopeContext {
        agents: &DisabledAgents,
        auth,
        lookup,
        database: None,
    }
}

fn entity_query(
    entity_ids: Option<Vec<String>>,
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> EntityQuery {
    EntityQuery {
        entity_ids,
        exclude_entity_ids: Vec::new(),
        api_key_hash: None,
        start_date: start_date.map(str::to_owned),
        end_date: end_date.map(str::to_owned),
        model: None,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
    }
}

fn assert_date_range_error(
    start_date: Option<&str>,
    end_date: Option<&str>,
    expected: Option<&str>,
    user_aggregated: bool,
) {
    let query = entity_query(None, start_date, end_date);
    let wanted = expected.map(|reason| InvalidDateRange {
        reason: String::from(reason),
    });
    assert_eq!(date_range_error(&query, user_aggregated), wanted);
}

#[rstest]
#[case::missing_both(None, None, Some("Please provide start_date and end_date"))]
#[case::missing_start(
    None,
    Some("2026-09-30"),
    Some("Please provide start_date and end_date")
)]
#[case::missing_end(
    Some("2026-09-24"),
    None,
    Some("Please provide start_date and end_date")
)]
#[case::short_month(
    Some("2026-9-24"),
    Some("2026-09-30"),
    Some("start_date and end_date must be valid YYYY-MM-DD dates")
)]
#[case::compact_form(
    Some("20260924"),
    Some("20260930"),
    Some("start_date and end_date must be valid YYYY-MM-DD dates")
)]
#[case::impossible_day(
    Some("2026-02-30"),
    Some("2026-03-01"),
    Some("start_date and end_date must be valid YYYY-MM-DD dates")
)]
#[case::year_zero(
    Some("0000-01-01"),
    Some("2026-01-01"),
    Some("start_date and end_date must be valid YYYY-MM-DD dates")
)]
#[case::reversed(
    Some("2026-10-01"),
    Some("2026-09-01"),
    Some("end_date must be on or after start_date")
)]
#[case::over_400_days(
    Some("2026-01-01"),
    Some("2027-02-06"),
    Some("Date range must be at most 400 days")
)]
#[case::exactly_400_days(Some("2026-01-01"), Some("2027-02-05"), None)]
fn date_aggregated_range_follows_the_aggregated_check(
    #[case] start_date: Option<&str>,
    #[case] end_date: Option<&str>,
    #[case] expected: Option<&str>,
) {
    assert_date_range_error(start_date, end_date, expected, false);
}

#[rstest]
#[case::missing_both(None, None, Some("Please provide start_date and end_date"))]
#[case::short_month(
    Some("2026-9-24"),
    Some("2026-09-30"),
    Some("start_date and end_date must be valid YYYY-MM-DD dates")
)]
#[case::reversed_is_accepted(Some("2026-10-01"), Some("2026-09-01"), None)]
#[case::over_400_days_is_accepted(Some("2026-01-01"), Some("2027-02-06"), None)]
#[case::valid(Some("2026-09-01"), Some("2026-09-02"), None)]
fn date_user_aggregated_range_checks_only_canonical_dates(
    #[case] start_date: Option<&str>,
    #[case] end_date: Option<&str>,
    #[case] expected: Option<&str>,
) {
    assert_date_range_error(start_date, end_date, expected, true);
}

#[tokio::test]
async fn scope_bad_date_answers_400_before_the_resolver() {
    let caller = auth("user-1");
    let lookup = user_lookup().unwrap();
    let query = entity_query(Some(vec![String::from("user-2")]), None, None);
    let error = resolved_scope(Entity::User, &context(&caller, &lookup), &query, false)
        .await
        .unwrap_err();
    let DailyActivityScopeError::Public(public) = error else {
        panic!("a missing date range is the public 400");
    };
    assert_eq!(public.status_code, 400);
    assert_eq!(
        public.detail.error,
        "Please provide start_date and end_date"
    );
}

#[tokio::test]
async fn scope_denial_is_the_user_403() {
    let caller = auth("user-1");
    let lookup = user_lookup().unwrap();
    let query = entity_query(
        Some(vec![String::from("user-2")]),
        Some("2026-09-01"),
        Some("2026-09-02"),
    );
    let error = resolved_scope(Entity::User, &context(&caller, &lookup), &query, false)
        .await
        .unwrap_err();
    let DailyActivityScopeError::Public(public) = error else {
        panic!("the user resolver's denial is the public error");
    };
    assert_eq!(public.status_code, 403);
    assert_eq!(
        public.detail.error,
        "Non-admin users can only view their own spend data."
    );
}

#[tokio::test]
async fn scope_allowed_caller_keeps_the_resolved_scope() {
    let caller = auth("user-1");
    let lookup = user_lookup().unwrap();
    let query = entity_query(None, Some("2026-09-01"), Some("2026-09-02"));
    let resolved = resolved_scope(Entity::User, &context(&caller, &lookup), &query, false)
        .await
        .unwrap();
    let expected = resolve_entity_scope(Entity::User, &context(&caller, &lookup), &query)
        .await
        .unwrap();
    assert_eq!(resolved, expected);
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("user-1")])
    );
}

#[tokio::test]
async fn scope_non_denial_error_passes_through() {
    let caller = auth("user-1");
    let lookup = user_lookup().unwrap();
    let query = entity_query(None, Some("2026-09-01"), Some("2026-09-02"));
    let error = resolved_scope(Entity::Agent, &context(&caller, &lookup), &query, false)
        .await
        .unwrap_err();
    let DailyActivityScopeError::Resolver(EntityScopeError::Agent(failure)) = error else {
        panic!("expected a feature denial");
    };
    assert_eq!(failure.status_code().as_u16(), 403);
}

#[rstest]
#[case::forbidden(ScopeDenial::Forbidden, 403_u16)]
#[case::not_found(ScopeDenial::NotFound, 404_u16)]
fn scope_from_splits_denied(#[case] status: ScopeDenial, #[case] expected_status: u16) {
    let denied = ScopeDenied {
        status,
        reason: String::from("Non-admin users can only view their own spend data."),
    };
    let error = DailyActivityScopeError::from(EntityScopeError::Denied(denied));
    let displayed = error.to_string();
    let DailyActivityScopeError::Public(public) = error else {
        panic!("a denial is the public error");
    };
    assert_eq!(public.status_code, expected_status);
    assert_eq!(
        public.detail.error,
        "Non-admin users can only view their own spend data."
    );
    assert_eq!(
        displayed,
        "Non-admin users can only view their own spend data."
    );
}

#[rstest]
#[case::tag(
    EntityScopeError::Tag(TagReadError::BadRequest {
        message: String::from("bad tag")
    }),
    "bad tag"
)]
#[case::agents(
    EntityScopeError::Agent(AgentActivityError::Feature(FeatureAccessError::Disabled(
        FeatureName::Agents
    ))),
    "Access to agents is disabled for your role. Contact your proxy admin."
)]
fn scope_from_keeps_non_denial_errors(#[case] resolver: EntityScopeError, #[case] expected: &str) {
    let error = DailyActivityScopeError::from(resolver);
    let displayed = error.to_string();
    let DailyActivityScopeError::Resolver(kept) = error else {
        panic!("a non-denial stays a resolver error");
    };
    assert_eq!(kept.to_string(), expected);
    assert_eq!(displayed, expected);
}

#[test]
fn lookup_missing_database_is_the_db_not_connected_error() {
    let result = daily_activity_dependencies(None, Arc::new(SpendLogHistory::default()));
    let Err(error) = result else {
        panic!("a missing database handle is an error");
    };
    let message = String::from(CommonProxyErrors::DbNotConnectedError.as_str());
    assert_eq!(
        error,
        ProxyCheckError::Database {
            message: message.clone()
        }
    );
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error.detail(),
        Some(BTreeMap::from([(
            String::from("error"),
            Json::Text(message)
        )]))
    );
}

#[test]
fn lookup_with_a_handle_returns_the_factory_repository() {
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let history = Arc::new(SpendLogHistory::default());
    let dependencies = daily_activity_dependencies(Some(&stores), Arc::clone(&history)).unwrap();
    assert!(Arc::ptr_eq(&dependencies.database, &stores.writer));
    assert!(Arc::ptr_eq(
        &dependencies.repository.proxy_reads.history,
        &history
    ));
    assert!(dependencies.repository.proxy_reads.store.pool.is_none());
}

// the distinct keys of the aggregated report, and the keys of the first row page in key order
async fn activity_keys(
    dependencies: &DailyActivityDependencies,
    scope: &DailyActivityScope,
) -> (i64, Vec<String>) {
    let repository = &dependencies.repository;
    let report = repository.aggregated(scope, false, 10).await.unwrap();
    let page = repository.daily_rows(scope, 1, 10).await.unwrap();
    let mut keys: Vec<String> = page.rows.into_iter().map(|row| row.api_key).collect();
    keys.sort();
    (report.distinct_api_keys, keys)
}

// a writer and a replica whose daily spend rows differ, so every answer names the side that holds it
async fn replica_pair() -> (Database, Database) {
    let writer = database().await;
    let reader = database().await;
    insert_daily_spend(&writer.store, "sk-writer", "user-1", "2026-09-01").await;
    insert_daily_spend(&reader.store, "sk-replica-a", "user-1", "2026-09-01").await;
    insert_daily_spend(&reader.store, "sk-replica-b", "user-1", "2026-09-02").await;
    (writer, reader)
}

// LiteLLM's daily activity reads go through prisma_client.db, so the replica answers until a probe marks it down
#[tokio::test]
async fn store_activity_reads_the_replica() {
    let (writer_database, reader_database) = replica_pair().await;
    let stores = RoutedStores {
        writer: Arc::new(writer_database.store.clone()),
        reader: Arc::new(reader_database.store.clone()),
        availability: Arc::new(Availability::default()),
    };
    let history = Arc::new(SpendLogHistory::default());
    let dependencies = daily_activity_dependencies(Some(&stores), history).unwrap();
    let scope = DailyActivityScope::try_from(DailyActivityScopeInput {
        table: DailyActivityTable::User,
        entity_id_field: String::from("user_id"),
        start_date: String::from("2026-09-01"),
        end_date: String::from("2026-09-02"),
        entity_ids: None,
        api_keys: None,
        exclude_entity_ids: Vec::new(),
        model: None,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
    })
    .unwrap();
    let replica_keys = vec![String::from("sk-replica-a"), String::from("sk-replica-b")];
    assert_eq!(
        activity_keys(&dependencies, &scope).await,
        (2, replica_keys)
    );
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let writer_keys = vec![String::from("sk-writer")];
    assert_eq!(activity_keys(&dependencies, &scope).await, (1, writer_keys));
    drop(dependencies);
    drop(stores);
    close(writer_database).await;
    close(reader_database).await;
}

#[test]
fn wire_key_activity_row_keeps_litellm_field_names_and_order() {
    let row = KeyActivityRow {
        api_key: String::from("sk-1"),
        metrics: SpendMetrics::default(),
        metadata: KeyMetadata::default(),
    };
    let expected =
        format!(r#"{{"api_key":"sk-1","metrics":{SPEND_ZERO},"metadata":{KEY_METADATA_NULLS}}}"#);
    assert_eq!(serde_json::to_string(&row).unwrap(), expected);
}

#[test]
fn wire_key_search_response_wraps_rows_under_api_keys() {
    let response = DailyActivityKeySearchResponse {
        api_keys: vec![KeyActivityRow {
            api_key: String::from("sk-1"),
            metrics: SpendMetrics::default(),
            metadata: KeyMetadata::default(),
        }],
    };
    let expected = format!(
        r#"{{"api_keys":[{{"api_key":"sk-1","metrics":{SPEND_ZERO},"metadata":{KEY_METADATA_NULLS}}}]}}"#
    );
    assert_eq!(serde_json::to_string(&response).unwrap(), expected);
}

#[test]
fn wire_metadata_values_keep_litellm_names_and_nulls() {
    let metrics: SpendMetrics = serde_json::from_str(SPEND_VALUES).unwrap();
    let row = KeyActivityRow {
        api_key: String::from("sk-2"),
        metrics,
        metadata: KeyMetadata {
            key_alias: Some(String::from("alias")),
            team_id: None,
            user_id: Some(String::from("user-1")),
            user_email: None,
            key_exists: Some(true),
        },
    };
    let expected = format!(
        r#"{{"api_key":"sk-2","metrics":{SPEND_VALUES},"metadata":{{"key_alias":"alias","team_id":null,"user_id":"user-1","user_email":null,"key_exists":true}}}}"#
    );
    assert_eq!(serde_json::to_string(&row).unwrap(), expected);
}
