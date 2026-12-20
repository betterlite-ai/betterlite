#![cfg(test)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_analytics::daily_metrics::KeyMetadata;
use betterlite_db::daily_activity_contracts::{KeyPage, KeySpendRow};
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use rstest::rstest;
use rust_decimal::Decimal;
use tracing::subscriber::set_default;

use self::support::{
    ADMIN, ALICE, Call, DATES, FakeRepository, Fault, SERVICE_ACCOUNT, USER_CACHE_LEAKAGE,
    USER_KEYS, USER_MODEL_TOP_KEYS, all_resolvers, app, built_source, caller, capture_logs, get,
    metadata_row, reply_of, resolved, spend_row, state_without_database, user_app, window,
};
use crate::daily_activity_routes::error::{FailureLine, RouteError};
use crate::daily_activity_routes::mapping::{key_activity_row, key_activity_rows, key_metadata};
use crate::daily_activity_routes::response::{
    CacheLeakageKeysResponse, DailyActivityKeyPageResponse, KeySpendActivityRow, KeySpendMetrics,
    ModelTopKeysResponse,
};
use crate::daily_activity_scopes::resolvers::USER_RESOLVER;

#[tokio::test]
async fn route_key_page_answers_the_default_page() {
    let mut repository = FakeRepository::default();
    repository.page = KeyPage {
        rows: vec![spend_row("sk-a"), spend_row("sk-b")],
        total_api_keys: 7,
    };
    let fake = Arc::new(repository);
    let uri = format!("{USER_KEYS}?{DATES}");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("\"total_api_keys\":7"));
    assert!(reply.body.contains("\"offset\":0,\"limit\":50"));
    let Call::KeyPage { offset, limit, .. } = &fake.calls()[0] else {
        panic!("the key page call");
    };
    assert_eq!((*offset, *limit), (0, 50));
}

#[tokio::test]
async fn route_key_page_echoes_offset_and_limit() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&offset=4&limit=7");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("\"offset\":4,\"limit\":7"));
    let Call::KeyPage { offset, limit, .. } = &fake.calls()[0] else {
        panic!("the key page call");
    };
    assert_eq!((*offset, *limit), (4, 7));
}

#[tokio::test]
async fn route_key_page_reads_the_last_repeated_parameter() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&offset=1&offset=4&limit=7");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    let Call::KeyPage { offset, limit, .. } = &fake.calls()[0] else {
        panic!("the key page call");
    };
    assert_eq!((*offset, *limit), (4, 7));
}

#[tokio::test]
async fn route_key_page_accepts_the_maximum_limit() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&limit=100");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("\"limit\":100"));
    let Call::KeyPage { limit, .. } = &fake.calls()[0] else {
        panic!("the key page call");
    };
    assert_eq!(*limit, 100);
}

#[tokio::test]
async fn route_key_page_accepts_a_zero_fraction_integer() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&offset=4.0&limit=7.0");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("\"offset\":4,\"limit\":7"));
    let Call::KeyPage { offset, limit, .. } = &fake.calls()[0] else {
        panic!("the key page call");
    };
    assert_eq!((*offset, *limit), (4, 7));
}

#[tokio::test]
async fn route_key_page_saturates_an_offset_beyond_i64() {
    let uri = format!("{USER_KEYS}?{DATES}&offset=99999999999999999999");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains(r#""offset":9223372036854775807"#));
}

#[tokio::test]
async fn route_key_page_rejects_a_fractional_integer() {
    let uri = format!("{USER_KEYS}?{DATES}&timezone=1.5");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"int_parsing","loc":["query","timezone"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
    );
}

#[tokio::test]
async fn route_key_page_rejects_a_malformed_integer_group() {
    let uri = format!("{USER_KEYS}?{DATES}&limit=1__0");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"int_parsing","loc":["query","limit"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
    );
}

#[rstest]
#[case::limit_over_max(
    "limit=101",
    r#"{"detail":[{"type":"less_than_equal","loc":["query","limit"],"msg":"Input should be less than or equal to 100"}]}"#
)]
#[case::limit_zero(
    "limit=0",
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1"}]}"#
)]
#[case::negative_offset(
    "offset=-1",
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","offset"],"msg":"Input should be greater than or equal to 0"}]}"#
)]
#[tokio::test]
async fn route_key_page_rejects_out_of_range_values(#[case] parameters: &str, #[case] body: &str) {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&{parameters}");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, body);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn route_key_page_rejects_a_malformed_timezone() {
    let uri = format!("{USER_KEYS}?{DATES}&timezone=soon");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"int_parsing","loc":["query","timezone"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
    );
}

#[tokio::test]
async fn route_key_page_rejects_a_malformed_current_day_flag() {
    let uri = format!("{USER_KEYS}?{DATES}&include_current_utc_day=maybe");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"bool_parsing","loc":["query","include_current_utc_day"],"msg":"Input should be a valid boolean, unable to interpret input"}]}"#
    );
}

#[tokio::test]
async fn route_key_page_reports_entity_issues_before_handler_issues() {
    let uri = format!("{USER_KEYS}?{DATES}&limit=0&timezone=soon");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"int_parsing","loc":["query","timezone"],"msg":"Input should be a valid integer, unable to parse string as an integer"},{"type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1"}]}"#
    );
}

#[rstest]
#[case::missing("", "Please provide start_date and end_date")]
#[case::non_canonical(
    "start_date=2026-1-1&end_date=2026-01-02",
    "start_date and end_date must be valid YYYY-MM-DD dates"
)]
#[case::reversed(
    "start_date=2026-01-03&end_date=2026-01-01",
    "end_date must be on or after start_date"
)]
#[case::too_wide(
    "start_date=2025-01-01&end_date=2026-02-06",
    "Date range must be at most 400 days"
)]
#[tokio::test]
async fn route_key_page_rejects_bad_date_ranges(#[case] query: &str, #[case] message: &str) {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{query}");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let expected = format!(r#"{{"detail":{{"error":"{message}"}}}}"#);
    assert_eq!(reply.body, expected);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn route_key_page_accepts_a_400_day_range() {
    let uri = format!("{USER_KEYS}?start_date=2025-01-01&end_date=2026-02-05");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn route_key_page_denies_another_user_for_a_non_admin() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&user_id=bob");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ALICE)), &uri).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Non-admin users can only view their own spend data."}}"#
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn route_key_page_checks_the_date_range_before_the_scope() {
    let uri = format!("{USER_KEYS}?user_id=bob");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ALICE)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Please provide start_date and end_date"}}"#
    );
}

#[tokio::test]
async fn route_key_page_rejects_a_service_account() {
    let uri = format!("{USER_KEYS}?{DATES}");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(SERVICE_ACCOUNT)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Service-account keys cannot query user analytics. Use a user-bound key, or call as a proxy admin."}}"#
    );
}

#[tokio::test]
async fn route_key_page_answers_401_without_a_caller() {
    let uri = format!("{USER_KEYS}?{DATES}");
    let reply = get(user_app(Arc::new(FakeRepository::default())), None, &uri).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn route_key_page_missing_database_answers_500_before_validation() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_KEYS}?{DATES}&limit=0&timezone=soon");
    let state = state_without_database(Arc::clone(&fake));
    let reply = get(app(&USER_RESOLVER, state), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let text = CommonProxyErrors::DbNotConnectedError.as_str();
    let expected = format!(r#"{{"detail":{{"error":"{text}"}}}}"#);
    assert_eq!(reply.body, expected);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn route_model_top_keys_answers_the_default_page() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model_group=gpt-4");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply
            .body
            .contains("\"model\":\"gpt-4\",\"by_model_group\":true")
    );
    let Call::ModelTopKeys {
        model_group,
        by_model_group,
        limit,
        ..
    } = &fake.calls()[0]
    else {
        panic!("the model top keys call");
    };
    assert_eq!(model_group.as_str(), "gpt-4");
    assert_eq!((*by_model_group, *limit), (true, 5));
}

#[tokio::test]
async fn route_model_top_keys_echoes_the_model_group_not_the_model_filter() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model=claude&model_group=gpt-4");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("\"model\":\"gpt-4\""));
    let Call::ModelTopKeys { model_group, .. } = &fake.calls()[0] else {
        panic!("the model top keys call");
    };
    assert_eq!(model_group.as_str(), "gpt-4");
}

#[rstest]
#[case::false_word("false", false)]
#[case::zero("0", false)]
#[case::off("off", false)]
#[case::upper_true("TRUE", true)]
#[case::yes("yes", true)]
#[case::one("1", true)]
#[tokio::test]
async fn route_model_top_keys_reads_the_by_model_group_flag(
    #[case] raw: &str,
    #[case] expected: bool,
) {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model_group=gpt-4&by_model_group={raw}");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    let Call::ModelTopKeys { by_model_group, .. } = &fake.calls()[0] else {
        panic!("the model top keys call");
    };
    assert_eq!(*by_model_group, expected);
}

#[rstest]
#[case::missing(
    "",
    r#"{"detail":[{"type":"missing","loc":["query","model_group"],"msg":"Field required"}]}"#
)]
#[case::empty(
    "&model_group=",
    r#"{"detail":[{"type":"string_too_short","loc":["query","model_group"],"msg":"String should have at least 1 character"}]}"#
)]
#[tokio::test]
async fn route_model_top_keys_requires_a_model_group(#[case] extra: &str, #[case] body: &str) {
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}{extra}");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, body);
}

#[tokio::test]
async fn route_model_top_keys_accepts_the_maximum_limit() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model_group=gpt-4&limit=100");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    let Call::ModelTopKeys { limit, .. } = &fake.calls()[0] else {
        panic!("the model top keys call");
    };
    assert_eq!(*limit, 100);
}

#[tokio::test]
async fn route_model_top_keys_rejects_limit_over_max() {
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model_group=gpt-4&limit=101");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"less_than_equal","loc":["query","limit"],"msg":"Input should be less than or equal to 100"}]}"#
    );
}

#[tokio::test]
async fn route_model_top_keys_rejects_a_malformed_flag() {
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model_group=gpt-4&by_model_group=maybe");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"bool_parsing","loc":["query","by_model_group"],"msg":"Input should be a valid boolean, unable to interpret input"}]}"#
    );
}

#[tokio::test]
async fn route_cache_leakage_answers_the_default_page() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_CACHE_LEAKAGE}?{DATES}");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, r#"{"api_keys":[]}"#);
    let Call::CacheLeakage { limit, .. } = &fake.calls()[0] else {
        panic!("the cache leakage call");
    };
    assert_eq!(*limit, 20);
}

#[tokio::test]
async fn route_cache_leakage_accepts_the_maximum_limit() {
    let fake = Arc::new(FakeRepository::default());
    let uri = format!("{USER_CACHE_LEAKAGE}?{DATES}&limit=100");
    let reply = get(user_app(Arc::clone(&fake)), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    let Call::CacheLeakage { limit, .. } = &fake.calls()[0] else {
        panic!("the cache leakage call");
    };
    assert_eq!(*limit, 100);
}

#[tokio::test]
async fn route_cache_leakage_rejects_limit_over_max() {
    let uri = format!("{USER_CACHE_LEAKAGE}?{DATES}&limit=101");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"less_than_equal","loc":["query","limit"],"msg":"Input should be less than or equal to 100"}]}"#
    );
}

#[tokio::test]
async fn route_cache_leakage_rejects_limit_zero() {
    let uri = format!("{USER_CACHE_LEAKAGE}?{DATES}&limit=0");
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        &uri,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1"}]}"#
    );
}

#[rstest]
#[case::user_keys(USER_KEYS)]
#[case::user_model_top_keys(USER_MODEL_TOP_KEYS)]
#[case::user_cache_leakage(USER_CACHE_LEAKAGE)]
#[case::team_keys("/team/daily/activity/aggregated/keys")]
#[case::team_model_top_keys("/team/daily/activity/aggregated/model_top_keys")]
#[case::tag_keys("/tag/daily/activity/aggregated/keys")]
#[case::tag_model_top_keys("/tag/daily/activity/aggregated/model_top_keys")]
#[case::organization_keys("/organization/daily/activity/aggregated/keys")]
#[case::organization_model_top_keys("/organization/daily/activity/aggregated/model_top_keys")]
#[case::customer_keys("/customer/daily/activity/aggregated/keys")]
#[case::customer_model_top_keys("/customer/daily/activity/aggregated/model_top_keys")]
#[case::end_user_keys("/end_user/daily/activity/aggregated/keys")]
#[case::end_user_model_top_keys("/end_user/daily/activity/aggregated/model_top_keys")]
#[case::agent_keys("/agent/daily/activity/aggregated/keys")]
#[case::agent_model_top_keys("/agent/daily/activity/aggregated/model_top_keys")]
#[tokio::test]
async fn route_registers_a_key_path_for_every_entity(#[case] path: &str) {
    let reply = get(all_resolvers(), None, path).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
}

#[tokio::test]
async fn route_agent_reports_answer_the_unbuilt_scope_as_the_analytics_500() {
    let uri = format!("/agent/daily/activity/aggregated/keys?{DATES}");
    let reply = get(all_resolvers(), Some(&caller(ADMIN)), &uri).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Failed to fetch analytics: agent analytics is not built yet"}}"#
    );
}

#[rstest]
#[case::team("/team/daily/activity/aggregated/cache_leakage_keys")]
#[case::tag("/tag/daily/activity/aggregated/cache_leakage_keys")]
#[case::organization("/organization/daily/activity/aggregated/cache_leakage_keys")]
#[case::customer("/customer/daily/activity/aggregated/cache_leakage_keys")]
#[case::end_user("/end_user/daily/activity/aggregated/cache_leakage_keys")]
#[case::agent("/agent/daily/activity/aggregated/cache_leakage_keys")]
#[tokio::test]
async fn route_cache_leakage_is_not_registered_for_other_entities(#[case] path: &str) {
    let reply = get(all_resolvers(), None, path).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
}

#[tokio::test]
async fn route_team_scope_failure_maps_to_404_with_detail_error() {
    let error = TeamActivityError::UserNotFound {
        user_id: String::from("nobody"),
    };
    let reply = reply_of(RouteError::from(error).into_response(FailureLine::KeyPage)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"User= nobody not found"}}"#
    );
}

#[tokio::test]
async fn route_organization_admin_denial_maps_to_403_with_detail_error() {
    let error = OrganizationActivityError::Forbidden {
        organization_id: String::from("org-1"),
    };
    let reply = reply_of(RouteError::from(error).into_response(FailureLine::KeyPage)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"User is not org_admin for Organization= org-1."}}"#
    );
}

#[tokio::test]
async fn route_built_repository_answers_no_database_for_every_read() {
    let source = built_source();
    let repository = source.repository();
    let scope = resolved("2026-01-01", "2026-01-03").await;
    let page = repository.key_page(&scope.scope, 0, 50).await.unwrap_err();
    assert!(matches!(
        page,
        DailyActivityRepositoryError::Database(DbError::NoDbConnected)
    ));
    let top_keys = repository
        .model_top_keys(&scope.scope, "gpt-4", true, 5)
        .await
        .unwrap_err();
    assert!(matches!(
        top_keys,
        DailyActivityRepositoryError::Database(DbError::NoDbConnected)
    ));
    let leakage = repository
        .cache_leakage_keys(&scope.scope, 20)
        .await
        .unwrap_err();
    assert!(matches!(
        leakage,
        DailyActivityRepositoryError::Database(DbError::NoDbConnected)
    ));
    let keys = BTreeSet::from([String::from("sk-a")]);
    let metadata = repository
        .key_metadata(&keys, window("2026-01-01", "2026-01-03"))
        .await
        .unwrap_err();
    assert!(matches!(
        metadata,
        DailyActivityRepositoryError::Database(DbError::NoDbConnected)
    ));
}

#[tokio::test]
async fn mapping_key_activity_rows_reads_metadata_once_for_the_key_set_and_scope_window() {
    let mut repository = FakeRepository::default();
    repository.metadata = BTreeMap::from([
        (String::from("sk-a"), metadata_row("sk-a", "alias-a")),
        (String::from("sk-b"), metadata_row("sk-b", "alias-b")),
    ]);
    let fake = Arc::new(repository);
    let scope = resolved("2026-01-01", "2026-01-03").await;
    let rows = vec![spend_row("sk-a"), spend_row("sk-b"), spend_row("sk-a")];
    let mapped = key_activity_rows(fake.as_ref(), rows, &scope)
        .await
        .unwrap();
    assert_eq!(mapped.len(), 3);
    let expected = Call::Metadata {
        api_keys: BTreeSet::from([String::from("sk-a"), String::from("sk-b")]),
        window: window("2026-01-01", "2026-01-03"),
    };
    assert_eq!(fake.calls(), vec![expected]);
}

#[tokio::test]
async fn mapping_key_activity_rows_reads_metadata_for_an_empty_row_list() {
    let fake = Arc::new(FakeRepository::default());
    let scope = resolved("2026-01-01", "2026-01-03").await;
    let mapped = key_activity_rows(fake.as_ref(), Vec::new(), &scope)
        .await
        .unwrap();
    assert!(mapped.is_empty());
    let expected = Call::Metadata {
        api_keys: BTreeSet::new(),
        window: window("2026-01-01", "2026-01-03"),
    };
    assert_eq!(fake.calls(), vec![expected]);
}

#[tokio::test]
async fn mapping_key_activity_rows_keeps_order_and_nulls_a_missing_row() {
    let mut repository = FakeRepository::default();
    repository.metadata = BTreeMap::from([(String::from("sk-a"), metadata_row("sk-a", "alias-a"))]);
    let fake = Arc::new(repository);
    let scope = resolved("2026-01-01", "2026-01-03").await;
    let rows = vec![spend_row("sk-a"), spend_row("sk-b"), spend_row("sk-a")];
    let mapped = key_activity_rows(fake.as_ref(), rows, &scope)
        .await
        .unwrap();
    assert_eq!(mapped[0].api_key, "sk-a");
    assert_eq!(mapped[1].api_key, "sk-b");
    assert_eq!(mapped[2].api_key, "sk-a");
    assert_eq!(mapped[0].metadata.key_alias.as_deref(), Some("alias-a"));
    assert_eq!(mapped[1].metadata, KeyMetadata::default());
}

#[test]
fn mapping_key_metadata_carries_every_row_field() {
    let map = BTreeMap::from([(String::from("sk-a"), metadata_row("sk-a", "alias-a"))]);
    let metadata = key_metadata("sk-a", &map);
    assert_eq!(
        metadata,
        KeyMetadata {
            key_alias: Some(String::from("alias-a")),
            team_id: Some(String::from("team-1")),
            user_id: Some(String::from("user-1")),
            user_email: Some(String::from("user@example.com")),
            key_exists: Some(true),
        }
    );
}

#[test]
fn mapping_key_metadata_answers_nulls_for_a_key_without_a_row() {
    let metadata = key_metadata("missing", &BTreeMap::new());
    assert_eq!(metadata, KeyMetadata::default());
}

#[test]
fn mapping_key_activity_row_copies_every_metric() {
    let row = KeySpendRow {
        api_key: String::from("sk-a"),
        spend: Decimal::new(125, 2),
        prompt_tokens: 11,
        completion_tokens: 12,
        total_tokens: 23,
        api_requests: 13,
        successful_requests: 10,
        failed_requests: 3,
        cache_read_input_tokens: 7,
        cache_creation_input_tokens: 9,
    };
    let activity = key_activity_row(row, &BTreeMap::new());
    assert_eq!(activity.api_key, "sk-a");
    assert_eq!(activity.metrics.spend, Decimal::new(125, 2));
    assert_eq!(activity.metrics.prompt_tokens, 11);
    assert_eq!(activity.metrics.completion_tokens, 12);
    assert_eq!(activity.metrics.total_tokens, 23);
    assert_eq!(activity.metrics.api_requests, 13);
    assert_eq!(activity.metrics.successful_requests, 10);
    assert_eq!(activity.metrics.failed_requests, 3);
    assert_eq!(activity.metrics.cache_read_input_tokens, 7);
    assert_eq!(activity.metrics.cache_creation_input_tokens, 9);
    assert_eq!(activity.metadata, KeyMetadata::default());
}

#[test]
fn wire_key_page_response_uses_litellm_field_order() {
    let response = DailyActivityKeyPageResponse {
        api_keys: vec![KeySpendActivityRow {
            api_key: String::from("sk-1"),
            metrics: KeySpendMetrics {
                spend: Decimal::new(15, 1),
                prompt_tokens: 1,
                completion_tokens: 2,
                total_tokens: 3,
                api_requests: 4,
                successful_requests: 5,
                failed_requests: 6,
                cache_read_input_tokens: 7,
                cache_creation_input_tokens: 8,
            },
            metadata: KeyMetadata {
                key_alias: Some(String::from("alias")),
                team_id: None,
                user_id: Some(String::from("user-1")),
                user_email: None,
                key_exists: Some(true),
            },
        }],
        total_api_keys: 3,
        offset: 0,
        limit: 50,
    };
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"api_keys":[{"api_key":"sk-1","metrics":{"spend":1.5,"prompt_tokens":1,"completion_tokens":2,"total_tokens":3,"api_requests":4,"successful_requests":5,"failed_requests":6,"cache_read_input_tokens":7,"cache_creation_input_tokens":8},"metadata":{"key_alias":"alias","team_id":null,"user_id":"user-1","user_email":null,"key_exists":true}}],"total_api_keys":3,"offset":0,"limit":50}"#
    );
}

#[test]
fn wire_model_top_keys_response_uses_litellm_field_order_and_nulls() {
    let response = ModelTopKeysResponse {
        model: String::from("gpt-4"),
        by_model_group: false,
        api_keys: vec![KeySpendActivityRow {
            api_key: String::from("sk-1"),
            metrics: KeySpendMetrics {
                spend: Decimal::ZERO,
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
                api_requests: 0,
                successful_requests: 0,
                failed_requests: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            },
            metadata: KeyMetadata::default(),
        }],
    };
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"model":"gpt-4","by_model_group":false,"api_keys":[{"api_key":"sk-1","metrics":{"spend":0.0,"prompt_tokens":0,"completion_tokens":0,"total_tokens":0,"api_requests":0,"successful_requests":0,"failed_requests":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},"metadata":{"key_alias":null,"team_id":null,"user_id":null,"user_email":null,"key_exists":null}}]}"#
    );
}

#[test]
fn wire_cache_leakage_response_uses_litellm_field_order() {
    let response = CacheLeakageKeysResponse {
        api_keys: Vec::new(),
    };
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"api_keys":[]}"#
    );
}

#[test]
fn failure_status_code_reports_the_http_status_and_500_for_analytics() {
    let http = RouteError::Http {
        status: 403,
        error: String::from("denied"),
    };
    let analytics = RouteError::Analytics {
        message: String::from("boom"),
    };
    assert_eq!(http.status_code(), 403);
    assert_eq!(analytics.status_code(), 500);
}

#[tokio::test]
async fn failure_key_page_repository_error_answers_analytics_500_and_logs() {
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let mut fake = FakeRepository::default();
    fake.fault = Some(Fault::Page);
    let uri = format!("{USER_KEYS}?{DATES}");
    let reply = get(user_app(Arc::new(fake)), Some(&caller(ADMIN)), &uri).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Failed to fetch analytics: limit must be between 1 and 100"}}"#
    );
    assert!(
        logs.contents()
            .contains("Daily activity key page failed: limit must be between 1 and 100")
    );
}

#[tokio::test]
async fn failure_model_top_keys_repository_error_answers_analytics_500_and_logs() {
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let mut fake = FakeRepository::default();
    fake.fault = Some(Fault::TopKeys);
    let uri = format!("{USER_MODEL_TOP_KEYS}?{DATES}&model_group=gpt-4");
    let reply = get(user_app(Arc::new(fake)), Some(&caller(ADMIN)), &uri).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Failed to fetch analytics: limit must be between 1 and 100"}}"#
    );
    assert!(
        logs.contents()
            .contains("Daily activity model top keys failed: limit must be between 1 and 100")
    );
}

#[tokio::test]
async fn failure_cache_leakage_repository_error_answers_analytics_500_and_logs() {
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let mut fake = FakeRepository::default();
    fake.fault = Some(Fault::Leakage);
    let uri = format!("{USER_CACHE_LEAKAGE}?{DATES}");
    let reply = get(user_app(Arc::new(fake)), Some(&caller(ADMIN)), &uri).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Failed to fetch analytics: limit must be between 1 and 100"}}"#
    );
    assert!(
        logs.contents()
            .contains("Daily activity cache leakage keys failed: limit must be between 1 and 100")
    );
}

#[tokio::test]
async fn failure_key_page_metadata_error_answers_analytics_500_and_logs() {
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let mut fake = FakeRepository::default();
    fake.fault = Some(Fault::Metadata);
    let uri = format!("{USER_KEYS}?{DATES}");
    let reply = get(user_app(Arc::new(fake)), Some(&caller(ADMIN)), &uri).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Failed to fetch analytics: limit must be between 1 and 100"}}"#
    );
    assert!(
        logs.contents()
            .contains("Daily activity key page failed: limit must be between 1 and 100")
    );
}

#[tokio::test]
async fn failure_http_error_passes_through_without_the_analytics_log() {
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = get(
        user_app(Arc::new(FakeRepository::default())),
        Some(&caller(ADMIN)),
        USER_KEYS,
    )
    .await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Please provide start_date and end_date"}}"#
    );
    assert!(!logs.contents().contains("Failed to fetch analytics"));
}
