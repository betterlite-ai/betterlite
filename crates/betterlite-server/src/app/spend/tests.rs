#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{mount, mount_public};
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::routes::tests::router;
use crate::routes::tests::{empty_config, state_for};

fn master_key_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap()
}

async fn status_of(application: Router, uri: &str, authorization: Option<&str>) -> StatusCode {
    let mut request = Request::get(uri);
    if let Some(value) = authorization {
        request = request.header(AUTHORIZATION, value);
    }
    application
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[rstest]
#[case::cache_activity(CACHE_ACTIVITY_PATH, true)]
#[case::gateway_activity("/gateway/daily/activity", true)]
#[case::distinct("/tag/distinct", false)]
#[tokio::test]
async fn spend_mount_answers_the_routes_the_gate_admits(#[case] uri: &str, #[case] routed: bool) {
    let mounted = mount(Router::new(), &state_for(&empty_config()));
    let status = status_of(mounted, uri, None).await;
    assert_eq!(status != StatusCode::NOT_FOUND, routed);
}

#[rstest]
#[case::distinct("/tag/distinct")]
#[case::daily_active_users("/tag/dau")]
#[case::weekly_active_users("/tag/wau")]
#[case::monthly_active_users("/tag/mau")]
#[case::summary("/tag/summary?start_date=2024-01-01&end_date=2024-01-02")]
#[case::per_user("/tag/user-agent/per-user-analytics")]
#[tokio::test]
async fn spend_mount_public_guards_every_analytics_get(#[case] uri: &str) {
    let mounted = mount_public(Router::new(), &state_for(&master_key_config()));
    let refused = status_of(mounted.clone(), uri, None).await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    // without a database every handler answers LiteLLM's db_not_connected 500
    let answered = status_of(mounted, uri, Some("Bearer sk-master")).await;
    assert_eq!(answered, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn spend_mount_public_leaves_other_paths_unrouted() {
    let mounted = mount_public(Router::new(), &state_for(&master_key_config()));
    let tag_user = status_of(mounted.clone(), "/tag/user", Some("Bearer sk-master")).await;
    assert_eq!(tag_user, StatusCode::NOT_FOUND);
    let gateway = status_of(mounted, "/gateway/daily/activity", Some("Bearer sk-master")).await;
    assert_eq!(gateway, StatusCode::NOT_FOUND);
}

#[rstest]
#[case::distinct("/tag/distinct")]
#[case::daily_active_users("/tag/dau")]
#[case::weekly_active_users("/tag/wau")]
#[case::monthly_active_users("/tag/mau")]
#[case::summary("/tag/summary?start_date=2024-01-01&end_date=2024-01-02")]
#[case::per_user("/tag/user-agent/per-user-analytics")]
#[case::gateway_activity("/gateway/daily/activity")]
#[tokio::test]
async fn spend_routes_reach_their_handler_behind_auth(#[case] uri: &str) {
    let application = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let refused = status_of(application.clone(), uri, None).await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    let answered = status_of(application, uri, Some("Bearer sk-master")).await;
    assert_eq!(answered, StatusCode::INTERNAL_SERVER_ERROR);
}
