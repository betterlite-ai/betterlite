use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_db::encryption_scan::report::LocationCounts;
use betterlite_server_base::auth_context::AuthContext;

use super::super::route::{self, CHECK_PATH, MIGRATE_PATH};
use super::support::{
    self, Answer, Call, CheckBody, FakeService, MigrateBody, TestError, zero_counts,
};

async fn denied_both(caller: AuthContext) {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        MIGRATE_PATH,
        Some(caller.clone()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(text, FORBIDDEN);
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::GET,
        CHECK_PATH,
        Some(caller),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(text, FORBIDDEN);
}

async fn refused_bool(value: &str) {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run={value}"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text, BAD_BOOL);
}

const FORBIDDEN: &str =
    r#"{"detail":{"error":"Admin-only endpoint. Not allowed to access this."}}"#;
const DB_MISSING: &str = r#"{"detail":{"error":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}}"#;
const INTERNAL: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const BAD_BOOL: &str = r#"{"detail":[{"type":"bool_parsing","loc":["query","dry_run"],"msg":"Input should be a valid boolean, unable to interpret input"}]}"#;

#[tokio::test]
async fn migration_missing_auth_401() {
    let router: Router = route::routes::<FakeService>(None);
    let (status, text) = support::call(router, Method::POST, MIGRATE_PATH, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        text,
        r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#
    );
    let router: Router = route::routes::<FakeService>(None);
    let (status, _) = support::call(router, Method::GET, CHECK_PATH, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn migration_admin_only() {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.status, "success");
    let (status, _) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin_without_user()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        service.calls(),
        [
            Call::Migrate {
                dry_run: false,
                actor: Some("admin-1".to_owned()),
            },
            Call::Migrate {
                dry_run: false,
                actor: None,
            },
        ]
    );
    denied_both(support::viewer()).await;
    denied_both(support::team_admin()).await;
    denied_both(support::org_admin()).await;
    denied_both(support::ordinary()).await;
    assert_eq!(service.calls().len(), 2);
}

#[tokio::test]
async fn migration_denial_before_database() {
    let router: Router = route::routes::<FakeService>(None);
    let (status, text) = support::call(
        router,
        Method::POST,
        MIGRATE_PATH,
        Some(support::viewer()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(text, FORBIDDEN);
    let router: Router = route::routes::<FakeService>(None);
    let (status, text) = support::call(
        router,
        Method::GET,
        CHECK_PATH,
        Some(support::ordinary()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(text, FORBIDDEN);
}

#[tokio::test]
async fn migration_no_database() {
    let router: Router = route::routes::<FakeService>(None);
    let (status, text) = support::call(
        router,
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, DB_MISSING);
    let router: Router = route::routes::<FakeService>(None);
    let (status, text) =
        support::call(router, Method::GET, CHECK_PATH, Some(support::admin()), "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, DB_MISSING);
}

#[tokio::test]
async fn migration_algorithm_gate_error() {
    let service = Arc::new(FakeService::new(vec![Answer::Failure(
        TestError::AlgorithmGate,
    )]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, INTERNAL);
}

#[tokio::test]
async fn migration_missing_salt_error() {
    let service = Arc::new(FakeService::new(vec![Answer::Failure(
        TestError::MissingKey,
    )]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, INTERNAL);
}

#[tokio::test]
async fn migration_dry_run_default_false() {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.status, "success");
    assert!(!body.dry_run);
    assert_eq!(
        service.calls(),
        [Call::Migrate {
            dry_run: false,
            actor: Some("admin-1".to_owned()),
        }]
    );
}

#[tokio::test]
async fn migration_query_bool_422() {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    refused_bool("maybe").await;
    refused_bool("").await;
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run=maybe"),
        Some(support::viewer()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text, BAD_BOOL);
    assert!(service.calls().is_empty());
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run=TRUE"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert!(body.dry_run);
}

#[tokio::test]
async fn migration_body_flag_ignored() {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        r#"{"dry_run": true}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert!(!body.dry_run);
    assert_eq!(
        service.calls(),
        [Call::Migrate {
            dry_run: false,
            actor: Some("admin-1".to_owned()),
        }]
    );
}

#[tokio::test]
async fn migration_dry_run_gate_required() {
    let service = Arc::new(FakeService::new(vec![Answer::Failure(
        TestError::AlgorithmGate,
    )]));
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run=true"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, INTERNAL);
    assert_eq!(
        service.calls(),
        [Call::Migrate {
            dry_run: true,
            actor: Some("admin-1".to_owned()),
        }]
    );
}

#[tokio::test]
async fn check_legacy_algorithm_allowed() {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::GET,
        CHECK_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: CheckBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.status, "success");
    assert_eq!(service.calls(), [Call::Check]);
}

#[tokio::test]
async fn report_zero_fields() {
    let service = Arc::new(FakeService::new(vec![Answer::Report(support::report(
        "mcp_server",
        zero_counts(),
    ))]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run=true"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.report.residual_legacy, 0);
    assert_eq!(body.report.total_undecryptable, 0);
    assert_eq!(
        body.report.locations.get("mcp_server"),
        Some(&zero_counts())
    );
}

#[tokio::test]
async fn report_undecryptable_success() {
    let counts = LocationCounts {
        scanned: 3,
        migrated: 1,
        already_v2: 0,
        plaintext: 0,
        undecryptable: 2,
        legacy: 0,
    };
    let service = Arc::new(FakeService::new(vec![Answer::Report(support::report(
        "credentials",
        counts,
    ))]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.report.total_undecryptable, 2);
    assert_eq!(body.report.residual_legacy, 0);
    assert_eq!(
        body.report
            .locations
            .get("credentials")
            .map(|found| found.undecryptable),
        Some(2)
    );
}

#[tokio::test]
async fn check_omits_dry_run() {
    let service = Arc::new(FakeService::new(vec![support::healthy()]));
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::GET,
        &format!("{CHECK_PATH}?dry_run=true"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!text.contains("\"dry_run\""));
    let body: CheckBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.status, "success");
}

#[tokio::test]
async fn migration_repeat_residual_counts() {
    let residual = LocationCounts {
        scanned: 4,
        migrated: 0,
        already_v2: 0,
        plaintext: 2,
        undecryptable: 0,
        legacy: 2,
    };
    let service = Arc::new(FakeService::new(vec![
        Answer::Report(support::report("credentials", residual)),
        Answer::Report(support::report("credentials", zero_counts())),
    ]));
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first: MigrateBody = serde_json::from_str(&text).unwrap();
    assert_eq!(first.report.residual_legacy, 2);
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(&service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second: MigrateBody = serde_json::from_str(&text).unwrap();
    assert_eq!(second.report.residual_legacy, 0);
    assert_eq!(
        service.calls(),
        [
            Call::Migrate {
                dry_run: false,
                actor: Some("admin-1".to_owned()),
            },
            Call::Migrate {
                dry_run: false,
                actor: Some("admin-1".to_owned()),
            },
        ]
    );
}
