#![cfg(test)]

use std::collections::BTreeSet;
use std::future::ready;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::{Extension, Router};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::daily_activity_entities::agent::{AgentReportError, AgentScopes, AgentSelection};
use crate::daily_activity_entities::testing::{DisabledAgents, user_lookup};

use super::{is_registered_path, registered_paths, routes};

const CACHE_ACTIVITY: &str = "/global/activity/cache_hits";

const LITELLM_ORDER: [(&str, bool); 36] = [
    ("/user/daily/activity/aggregated", true),
    ("/user/daily/activity/aggregated/keys", true),
    ("/user/daily/activity/aggregated/search", true),
    ("/user/daily/activity/aggregated/model_top_keys", true),
    ("/user/daily/activity/export", true),
    ("/user/daily/activity/aggregated/cache_leakage_keys", true),
    ("/team/daily/activity/aggregated", true),
    ("/team/daily/activity/aggregated/keys", true),
    ("/team/daily/activity/aggregated/search", true),
    ("/team/daily/activity/aggregated/model_top_keys", true),
    ("/team/daily/activity/export", true),
    ("/tag/daily/activity/aggregated", true),
    ("/tag/daily/activity/aggregated/keys", true),
    ("/tag/daily/activity/aggregated/search", true),
    ("/tag/daily/activity/aggregated/model_top_keys", true),
    ("/tag/daily/activity/export", true),
    ("/organization/daily/activity/aggregated", true),
    ("/organization/daily/activity/aggregated/keys", true),
    ("/organization/daily/activity/aggregated/search", true),
    (
        "/organization/daily/activity/aggregated/model_top_keys",
        true,
    ),
    ("/organization/daily/activity/export", true),
    ("/customer/daily/activity/aggregated", true),
    ("/customer/daily/activity/aggregated/keys", true),
    ("/customer/daily/activity/aggregated/search", true),
    ("/customer/daily/activity/aggregated/model_top_keys", true),
    ("/customer/daily/activity/export", true),
    ("/end_user/daily/activity/aggregated", false),
    ("/end_user/daily/activity/aggregated/keys", false),
    ("/end_user/daily/activity/aggregated/search", false),
    ("/end_user/daily/activity/aggregated/model_top_keys", false),
    ("/end_user/daily/activity/export", false),
    ("/agent/daily/activity/aggregated", true),
    ("/agent/daily/activity/aggregated/keys", true),
    ("/agent/daily/activity/aggregated/search", true),
    ("/agent/daily/activity/aggregated/model_top_keys", true),
    ("/agent/daily/activity/export", true),
];

fn router() -> Router {
    let users = Arc::new(user_lookup().unwrap());
    let cache_activity =
        Router::new().route(CACHE_ACTIVITY, get(|| async { StatusCode::IM_A_TEAPOT }));
    routes(None, &users, cache_activity, &Arc::new(DisabledAgents))
}

async fn status(path: &str) -> StatusCode {
    router()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[test]
fn paths_follow_litellm_registration_order() {
    let paths = registered_paths();
    let listed: Vec<(&str, bool)> = paths
        .iter()
        .map(|registered| (registered.path.as_str(), registered.documented))
        .collect();
    assert_eq!(listed, LITELLM_ORDER);
}

#[test]
fn registers_each_path_once() {
    let paths = registered_paths();
    let distinct: BTreeSet<&str> = paths
        .iter()
        .map(|registered| registered.path.as_str())
        .collect();
    assert_eq!(distinct.len(), paths.len());
}

#[test]
fn end_user_paths_stay_out_of_the_schema() {
    let hidden: Vec<String> = registered_paths()
        .into_iter()
        .filter(|registered| !registered.documented)
        .map(|registered| registered.path)
        .collect();
    assert_eq!(
        hidden,
        [
            "/end_user/daily/activity/aggregated",
            "/end_user/daily/activity/aggregated/keys",
            "/end_user/daily/activity/aggregated/search",
            "/end_user/daily/activity/aggregated/model_top_keys",
            "/end_user/daily/activity/export",
        ]
    );
}

// every handler refuses a request without a caller, so 401 proves the GET reached a handler
#[rstest]
#[case::user_aggregated("/user/daily/activity/aggregated")]
#[case::user_keys("/user/daily/activity/aggregated/keys")]
#[case::user_search("/user/daily/activity/aggregated/search")]
#[case::user_model_top_keys("/user/daily/activity/aggregated/model_top_keys")]
#[case::user_export("/user/daily/activity/export")]
#[case::user_cache_leakage("/user/daily/activity/aggregated/cache_leakage_keys")]
#[case::team_aggregated("/team/daily/activity/aggregated")]
#[case::team_keys("/team/daily/activity/aggregated/keys")]
#[case::team_search("/team/daily/activity/aggregated/search")]
#[case::team_model_top_keys("/team/daily/activity/aggregated/model_top_keys")]
#[case::team_export("/team/daily/activity/export")]
#[case::tag_aggregated("/tag/daily/activity/aggregated")]
#[case::tag_keys("/tag/daily/activity/aggregated/keys")]
#[case::tag_search("/tag/daily/activity/aggregated/search")]
#[case::tag_model_top_keys("/tag/daily/activity/aggregated/model_top_keys")]
#[case::tag_export("/tag/daily/activity/export")]
#[case::organization_aggregated("/organization/daily/activity/aggregated")]
#[case::organization_keys("/organization/daily/activity/aggregated/keys")]
#[case::organization_search("/organization/daily/activity/aggregated/search")]
#[case::organization_model_top_keys("/organization/daily/activity/aggregated/model_top_keys")]
#[case::organization_export("/organization/daily/activity/export")]
#[case::customer_aggregated("/customer/daily/activity/aggregated")]
#[case::customer_keys("/customer/daily/activity/aggregated/keys")]
#[case::customer_search("/customer/daily/activity/aggregated/search")]
#[case::customer_model_top_keys("/customer/daily/activity/aggregated/model_top_keys")]
#[case::customer_export("/customer/daily/activity/export")]
#[case::end_user_aggregated("/end_user/daily/activity/aggregated")]
#[case::end_user_keys("/end_user/daily/activity/aggregated/keys")]
#[case::end_user_search("/end_user/daily/activity/aggregated/search")]
#[case::end_user_model_top_keys("/end_user/daily/activity/aggregated/model_top_keys")]
#[case::end_user_export("/end_user/daily/activity/export")]
#[case::agent_aggregated("/agent/daily/activity/aggregated")]
#[case::agent_keys("/agent/daily/activity/aggregated/keys")]
#[case::agent_search("/agent/daily/activity/aggregated/search")]
#[case::agent_model_top_keys("/agent/daily/activity/aggregated/model_top_keys")]
#[case::agent_export("/agent/daily/activity/export")]
#[tokio::test]
async fn every_path_answers_its_get(#[case] path: &str) {
    assert!(is_registered_path(path));
    assert_eq!(status(path).await, StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::team("/team/daily/activity/aggregated/cache_leakage_keys")]
#[case::tag("/tag/daily/activity/aggregated/cache_leakage_keys")]
#[case::organization("/organization/daily/activity/aggregated/cache_leakage_keys")]
#[case::customer("/customer/daily/activity/aggregated/cache_leakage_keys")]
#[case::end_user("/end_user/daily/activity/aggregated/cache_leakage_keys")]
#[case::agent("/agent/daily/activity/aggregated/cache_leakage_keys")]
#[tokio::test]
async fn cache_leakage_exists_only_under_user(#[case] path: &str) {
    assert!(!is_registered_path(path));
    assert_eq!(status(path).await, StatusCode::NOT_FOUND);
}

#[rstest]
#[case::daily_activity_page("/user/daily/activity")]
#[case::unknown_prefix("/project/daily/activity/aggregated")]
#[case::trailing_slash("/customer/daily/activity/aggregated/")]
#[case::no_leading_slash("agent/daily/activity/export")]
#[case::extra_segment("/end_user/daily/activity/export/extra")]
fn near_misses_are_not_registered_paths(#[case] path: &str) {
    assert!(!is_registered_path(path));
}

#[tokio::test]
async fn cache_activity_route_is_merged_after_the_loop() {
    assert_eq!(status(CACHE_ACTIVITY).await, StatusCode::IM_A_TEAPOT);
}

enum Failure {
    Policy,
    Group,
    Read,
}

impl AgentScopes for Failure {
    fn resolve_agents(
        &self,
        _: Option<Vec<String>>,
        _: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentSelection, AgentReportError>> + Send {
        let cause = match self {
            Self::Policy => AgentReportError::Access(AgentAccessError::PolicyUnavailable),
            Self::Group => AgentReportError::Access(AgentAccessError::Rejected {
                status: 503,
                detail: "Access group policy is unavailable".to_owned(),
            }),
            Self::Read => AgentReportError::Store(DbError::CreateNull),
        };
        ready(Err(cause))
    }
}

#[rstest]
#[case::policy(
    Failure::Policy,
    StatusCode::SERVICE_UNAVAILABLE,
    r#"{"detail":"Agent invocation policy is unavailable"}"#
)]
#[case::group(
    Failure::Group,
    StatusCode::SERVICE_UNAVAILABLE,
    r#"{"detail":"Access group policy is unavailable"}"#
)]
#[case::store(
    Failure::Read,
    StatusCode::INTERNAL_SERVER_ERROR,
    r#"{"detail":{"error":"Failed to fetch analytics: create returned no model"}}"#
)]
#[tokio::test]
async fn agent_failure_envelopes(
    #[case] failure: Failure,
    #[case] expected: StatusCode,
    #[case] detail: &str,
    #[values(
        "aggregated",
        "aggregated/search",
        "aggregated/keys",
        "aggregated/model_top_keys",
        "export"
    )]
    suffix: &str,
) {
    let database = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let users = Arc::new(user_lookup().unwrap());
    let app = routes(Some(database), &users, Router::new(), &Arc::new(failure))
        .layer(Extension(master_caller()));
    let uri = format!(
        "/agent/daily/activity/{suffix}?start_date=2026-03-01&end_date=2026-03-01&search=alias&model_group=gpt-4"
    );
    let response = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(bytes, detail);
}
