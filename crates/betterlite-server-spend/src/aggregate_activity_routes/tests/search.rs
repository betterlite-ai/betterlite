#[test]
fn search_rows_keep_the_found_order_and_drop_a_key_without_data() {
    let mut b_metrics = SpendMetrics::default();
    b_metrics.api_requests = 2;
    let mut a_metrics = SpendMetrics::default();
    a_metrics.api_requests = 1;
    let page = page_of(vec![daily(
        "2026-09-01",
        vec![
            ("sk-b", b_metrics, key_metadata("Bravo")),
            ("sk-a", a_metrics, key_metadata("Alpha")),
        ],
    )]);
    let keys = [
        String::from("sk-a"),
        String::from("sk-gone"),
        String::from("sk-b"),
    ];
    let rows = search_rows(&keys, &page).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].api_key, "sk-a");
    assert_eq!(rows[0].metrics.api_requests, 1);
    assert_eq!(rows[0].metadata, key_metadata("Alpha"));
    assert_eq!(rows[1].api_key, "sk-b");
    assert_eq!(rows[1].metrics.api_requests, 2);
}

#[test]
fn search_rows_sum_every_day_that_holds_the_key() {
    let mut first = SpendMetrics::default();
    first.spend = amount(1);
    first.prompt_tokens = 10;
    first.successful_requests = 2;
    let mut second = SpendMetrics::default();
    second.spend = amount(2);
    second.prompt_tokens = 20;
    second.successful_requests = 3;
    let page = page_of(vec![
        daily("2026-09-01", vec![("sk-a", first, key_metadata("First"))]),
        daily("2026-09-02", vec![("sk-a", second, key_metadata("Second"))]),
    ]);
    let rows = search_rows(&[String::from("sk-a")], &page).unwrap();
    assert_eq!(rows.len(), 1);
    let mut expected = SpendMetrics::default();
    expected.spend = amount(3);
    expected.prompt_tokens = 30;
    expected.successful_requests = 5;
    assert_eq!(rows[0].metrics, expected);
    assert_eq!(rows[0].metadata, key_metadata("First"));
}

#[test]
fn search_rows_of_no_keys_are_empty() {
    assert!(search_rows(&[], &a_page()).unwrap().is_empty());
}

#[test]
fn search_rows_report_an_overflow() {
    let mut high = SpendMetrics::default();
    high.prompt_tokens = i64::MAX;
    let mut one = SpendMetrics::default();
    one.prompt_tokens = 1;
    let page = page_of(vec![
        daily("2026-09-01", vec![("sk-a", high, key_metadata("A"))]),
        daily("2026-09-02", vec![("sk-a", one, key_metadata("A"))]),
    ]);
    let error = search_rows(&[String::from("sk-a")], &page).err().unwrap();
    assert_eq!(error, MetricsError::Overflow);
}

#[tokio::test]
async fn search_route_answers_empty_without_reading_the_aggregate() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let reply = search_reply(&app, &identity, "/user", &format!("search=zzz&{RANGE}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json::<SearchBody>(),
        SearchBody {
            api_keys: Vec::new()
        }
    );
    let searches = reports.search_calls();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].search, "zzz");
    assert_eq!(searches[0].limit, 100);
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn search_route_answers_the_rows_of_the_found_keys() {
    let reports = Arc::new(FakeReports::default());
    reports.set_keys(&["sk-a", "sk-b"]);
    let mut a_metrics = SpendMetrics::default();
    a_metrics.spend = amount(2);
    let mut b_metrics = SpendMetrics::default();
    b_metrics.api_requests = 3;
    reports.set_page(page_of(vec![daily(
        "2026-09-01",
        vec![
            ("sk-a", a_metrics.clone(), key_metadata("Alpha")),
            ("sk-b", b_metrics.clone(), key_metadata("Bravo")),
        ],
    )]));
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("search=sk&limit=2&{RANGE}");
    let reply = search_reply(&app, &identity, "/user", &query).await;
    assert_eq!(reply.status, StatusCode::OK);
    let expected = SearchBody {
        api_keys: vec![
            KeyRowBody {
                api_key: String::from("sk-a"),
                metrics: a_metrics,
                metadata: key_metadata("Alpha"),
            },
            KeyRowBody {
                api_key: String::from("sk-b"),
                metrics: b_metrics,
                metadata: key_metadata("Bravo"),
            },
        ],
    };
    assert_eq!(reply.json::<SearchBody>(), expected);
}

#[tokio::test]
async fn search_route_reads_the_aggregate_with_the_found_keys() {
    let reports = Arc::new(FakeReports::default());
    reports.set_keys(&["sk-a", "sk-b"]);
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("api_key=sk-filter&search=sk&limit=2&{RANGE}");
    let reply = search_reply(&app, &identity, "/user", &query).await;
    assert_eq!(reply.status, StatusCode::OK);
    let searches = reports.search_calls();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].search, "sk");
    assert_eq!(searches[0].limit, 2);
    assert_eq!(
        searches[0].scope.as_ref().api_keys,
        Some(vec![String::from("sk-filter")])
    );
    let calls = reports.aggregated_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].scope.as_ref().api_keys,
        Some(vec![String::from("sk-a"), String::from("sk-b")])
    );
    assert_eq!(calls[0].entity_metadata, None);
    assert!(!calls[0].include_entity_breakdown);
    assert_eq!(calls[0].api_key_limit, 100);
}

// the production source: the search reads the daily activity tables B10138's dependencies hand it
#[tokio::test]
async fn search_database_source_returns_the_repository_keys() {
    let database = Database::provision(SEARCH_SEED).await;
    let store = database.store();
    let history = Arc::new(SpendLogHistory::default());
    let dependencies =
        daily_activity_dependencies(Some(&store), store.as_ref().clone(), history).unwrap();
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
    let keys = dependencies.search_keys(&scope, "sk-", 100).await.unwrap();
    database.close().await;
    assert_eq!(keys, vec![String::from("sk-a")]);
}
