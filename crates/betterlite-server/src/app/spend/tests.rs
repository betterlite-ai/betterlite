#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use super::{cli_writer_store, estimates, logs, mount, mount_public, report_users};
use crate::auth::route_match::{CALLBACK_LOGS_PATH, admit};
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, router, state_for, state_in, state_over};
use crate::spend::capture_rate::credentials::BillingCredentials as _;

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

#[rstest]
#[case::activity(Method::GET, "/global/activity")]
#[case::activity_model(Method::GET, "/global/activity/model")]
#[case::activity_provider(Method::GET, "/global/spend/provider")]
#[case::deployment_errors(Method::GET, "/global/activity/exceptions/deployment")]
#[case::errors(Method::GET, "/global/activity/exceptions")]
#[case::reset(Method::POST, "/global/spend/reset")]
#[case::refresh(Method::POST, "/global/spend/refresh")]
#[case::end_users(Method::GET, "/global/all_end_users")]
#[case::end_user_spend(Method::POST, "/global/spend/end_users")]
#[case::keys(Method::GET, "/spend/keys")]
#[case::users(Method::GET, "/spend/users")]
#[case::tags(Method::GET, "/spend/tags")]
#[case::all_tags(Method::GET, "/global/spend/all_tag_names")]
#[case::daily_tags(Method::GET, "/global/spend/tags")]
#[case::monthly(Method::GET, "/global/spend/logs")]
#[case::total(Method::GET, "/global/spend")]
#[case::key_totals(Method::GET, "/global/spend/keys")]
#[case::model_totals(Method::GET, "/global/spend/models")]
#[case::team_totals(Method::GET, "/global/spend/teams")]
#[case::calculate(Method::POST, "/spend/calculate")]
#[case::budgets(Method::GET, "/provider/budgets")]
#[case::key(Method::GET, "/key/spend/report")]
#[case::user(Method::GET, "/user/spend/report")]
#[case::team(Method::GET, "/team/spend/report")]
#[case::organization(Method::GET, "/organization/spend/report")]
#[case::global(Method::GET, "/global/spend/report")]
#[case::detail(Method::GET, "/spend/logs/ui/r1")]
#[case::legacy(Method::GET, "/spend/logs")]
#[case::session(Method::GET, "/spend/logs/session/ui")]
#[case::ui(Method::GET, "/spend/logs/ui")]
#[case::public_v2(Method::GET, "/spend/logs/v2")]
#[case::capture(Method::GET, "/spend/capture_rate")]
#[tokio::test]
async fn reports_mount_admits_every_method_and_path(#[case] method: Method, #[case] path: &str) {
    admit(path, method.as_str()).unwrap();
    let application = mount(Router::new(), &state_for(&empty_config()));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
    assert_ne!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn reports_full_router_guards_reports_and_mounts_replay_once() {
    let state = state_for(&master_key_config());
    let application = router(state, Router::new(), Router::new());
    let replay = Request::post(CALLBACK_LOGS_PATH)
        .body(Body::empty())
        .unwrap();
    let reply = application.clone().oneshot(replay).await.unwrap();
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    let path = "/global/activity";
    let denied = status_of(application.clone(), path, None).await;
    assert_eq!(denied, StatusCode::UNAUTHORIZED);
    let missing_dates = status_of(application, path, Some("Bearer sk-master")).await;
    assert_eq!(missing_dates, StatusCode::BAD_REQUEST);
}

#[rstest]
#[case::unmounted_prediction("/global/predict/spend/logs")]
#[case::unknown_chart("/global/activity/exceptions/other")]
#[case::unknown_log("/spend/logs/ui/r1/extra")]
#[test]
fn reports_leave_unmounted_paths_unrecognized(#[case] path: &str) {
    admit(path, "GET").unwrap_err();
}

#[test]
fn reports_capture_uses_the_shared_billing_secret() {
    let config = empty_config();
    assert!(state_for(&config).shared.admin_key().unwrap().is_none());
    let environment = BTreeMap::from([("OPENAI_ADMIN_KEY".to_owned(), "billing".to_owned())]);
    let state = state_in(&config, environment);
    let key = state.shared.admin_key().unwrap().unwrap();
    assert!(!key.expose_secret().is_empty());
}

#[tokio::test]
async fn reports_log_readers_share_visibility_and_storage() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cold_storage_custom_logger: s3_v2\n")
    .unwrap();
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let state = state_over(&config, Some(stores));
    let (sessions, list, legacy, detail) = logs(&state, report_users(&state));
    assert!(list.store.is_some());
    assert!(legacy.store.is_some());
    assert!(list.enricher.is_some());
    assert!(Arc::ptr_eq(
        &sessions.store.unwrap(),
        &list.sessions.unwrap()
    ));
    assert!(sessions.scope.is_some());
    assert!(list.scope.is_some());
    assert!(detail.visibility.is_some());
    assert_eq!(detail.cold_storage.selected.as_deref(), Some("s3_v2"));
    assert!(detail.cold_storage.injected.is_none());
    assert!(Arc::ptr_eq(&detail.loggers, &detail.cold_storage.loggers));
}

#[tokio::test]
async fn reports_estimates_read_router_aliases_and_budget_windows() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
router_settings:
  model_group_alias: {public: chat}
  provider_budget_config:
    openai: {budget_limit: 12, time_period: 1d}
",
    )
    .unwrap();
    let state = state_for(&config);
    let handle = &state.shared.router;
    assert!(estimates(&state).unwrap().router.is_none());
    assert!(handle.install(router_from_config(&config, false)));
    let service = estimates(&state).unwrap();
    let port = service.router.as_ref().unwrap();
    assert_eq!(port.deployments().first().unwrap().model_name, "chat");
    let alias = port.model_group_alias().get("public").unwrap();
    assert_eq!(alias.resolved(), Some("chat"));
    let budget = port
        .provider_budget_config()
        .unwrap()
        .get("openai")
        .unwrap();
    assert_eq!(budget.max_budget, Some(Decimal::from(12_u32)));
    assert_eq!(budget.budget_duration.as_deref(), Some("1d"));
    assert!(port.budget_limiter().is_none());
}

#[tokio::test]
async fn reports_cli_writer_builds_the_configured_pool() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  database_url: postgresql://localhost/reporting\n")
    .unwrap();
    let writer = cli_writer_store(&state_for(&config)).unwrap();
    assert!(writer.pool.is_some());
}
