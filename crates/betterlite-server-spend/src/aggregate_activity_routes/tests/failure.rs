#[tokio::test]
async fn organization_denial_keeps_body() {
    let denied = OrganizationActivityError::Forbidden {
        organization_id: "ops".to_owned(),
    };
    let scope = DailyActivityScopeError::from(EntityScopeError::Organization(denied));
    let response = render(&scope_failure(RouteKind::Aggregated, scope));
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(
        bytes,
        r#"{"detail":{"error":"User is not org_admin for Organization= ops."}}"#
    );
}

#[tokio::test]
async fn agent_denial_stops_report() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::Agent, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let reply = aggregated_reply(&app, &identity, "/agent", RANGE).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&reply),
        "Access to agents is disabled for your role. Contact your proxy admin."
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn failure_search_scope_error_is_500_and_logged() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::Tag, &reports);
    let identity = caller(Some("user-1"), Some("internal_user"));
    let query = format!("search=sk&{RANGE}");
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = search_reply(&app, &identity, "/tag", &query).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_message(&reply),
        concat!(
            "Failed to fetch analytics: No DB Connected. See - ",
            "https://docs.litellm.ai/docs/proxy/virtual_keys"
        )
    );
    assert!(
        logs.contents()
            .contains("Daily activity key search failed: No DB Connected.")
    );
    assert!(reports.search_calls().is_empty());
}

#[tokio::test]
async fn failure_search_repository_error_is_500_and_logged() {
    let reports = Arc::new(FakeReports::default());
    reports.fail_search(DailyActivityRepositoryError::Limit { maximum: 100 });
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("search=sk&{RANGE}");
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = search_reply(&app, &identity, "/user", &query).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_message(&reply),
        "Failed to fetch analytics: limit must be between 1 and 100"
    );
    assert!(
        logs.contents()
            .contains("Daily activity key search failed: limit must be between 1 and 100")
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn failure_aggregated_http_error_passes_through_unlogged() {
    let reports = Arc::new(FakeReports::default());
    reports.fail_aggregate(PublicError {
        status_code: 503,
        detail: PublicErrorDetail {
            error: "already an HTTP error".to_owned(),
        },
    });
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = aggregated_reply(&app, &identity, "/user", RANGE).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error_message(&reply), "already an HTTP error");
    assert!(
        !logs
            .contents()
            .contains("Daily activity aggregation failed")
    );
}

#[tokio::test]
async fn failure_search_aggregate_http_error_passes_through_unlogged() {
    let reports = Arc::new(FakeReports::default());
    reports.set_keys(&["sk-a"]);
    reports.fail_aggregate(PublicError {
        status_code: 502,
        detail: PublicErrorDetail {
            error: "aggregate read failed".to_owned(),
        },
    });
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("search=sk&{RANGE}");
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = search_reply(&app, &identity, "/user", &query).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(error_message(&reply), "aggregate read failed");
    assert!(!logs.contents().contains("Daily activity key search failed"));
}

#[tokio::test]
async fn failure_team_user_not_found_passes_through_unlogged() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::Team, &reports);
    let identity = caller(None, Some("internal_user"));
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = aggregated_reply(&app, &identity, "/team", RANGE).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(error_message(&reply), "User= None not found");
    assert!(
        !logs
            .contents()
            .contains("Daily activity aggregation failed")
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn failure_metrics_overflow_is_500_and_logged() {
    let reports = Arc::new(FakeReports::default());
    reports.set_keys(&["sk-a"]);
    let mut high = zero_metrics();
    high.prompt_tokens = i64::MAX;
    let mut one = zero_metrics();
    one.prompt_tokens = 1;
    reports.set_page(page_of(vec![
        daily("2026-09-01", vec![("sk-a", high, key_metadata("A"))]),
        daily("2026-09-02", vec![("sk-a", one, key_metadata("A"))]),
    ]));
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("search=sk&{RANGE}");
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let reply = search_reply(&app, &identity, "/user", &query).await;
    drop(guard);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_message(&reply),
        "Failed to fetch analytics: metrics sum overflowed"
    );
    assert!(
        logs.contents()
            .contains("Daily activity key search failed: metrics sum overflowed")
    );
}
