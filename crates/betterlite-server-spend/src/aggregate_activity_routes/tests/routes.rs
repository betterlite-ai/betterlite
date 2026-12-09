const ALL_PREFIXES: [&str; 7] = [
    "/user",
    "/team",
    "/tag",
    "/organization",
    "/customer",
    "/end_user",
    "/agent",
];
const NON_USER_PREFIXES: [&str; 6] = [
    "/team",
    "/tag",
    "/organization",
    "/customer",
    "/end_user",
    "/agent",
];
const TWO_PER_PREFIX: [&str; 14] = [
    "/user/daily/activity/aggregated",
    "/user/daily/activity/aggregated/search",
    "/team/daily/activity/aggregated",
    "/team/daily/activity/aggregated/search",
    "/tag/daily/activity/aggregated",
    "/tag/daily/activity/aggregated/search",
    "/organization/daily/activity/aggregated",
    "/organization/daily/activity/aggregated/search",
    "/customer/daily/activity/aggregated",
    "/customer/daily/activity/aggregated/search",
    "/end_user/daily/activity/aggregated",
    "/end_user/daily/activity/aggregated/search",
    "/agent/daily/activity/aggregated",
    "/agent/daily/activity/aggregated/search",
];

#[tokio::test]
async fn route_each_prefix_serves_both_reports_behind_authentication() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let statuses = unauthenticated_statuses(&app, &TWO_PER_PREFIX).await;
    assert_eq!(statuses.len(), 14);
    assert!(
        statuses
            .iter()
            .all(|status| *status == StatusCode::UNAUTHORIZED)
    );
    let no_page = get(&app, None, "/user/daily/activity").await;
    assert_eq!(no_page.status, StatusCode::NOT_FOUND);
    let no_key_page = get(&app, None, "/user/daily/activity/aggregated/keys").await;
    assert_eq!(no_key_page.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn route_reports_answer_get_only() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(Some("user-1"), Some("internal_user"));
    let aggregated = format!("/user/daily/activity/aggregated?{RANGE}");
    let search = format!("/user/daily/activity/aggregated/search?search=sk&{RANGE}");
    assert_eq!(
        post(&app, Some(&identity), &aggregated).await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        post(&app, Some(&identity), &search).await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[tokio::test]
async fn route_end_user_answers_like_customer() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(Some("user-1"), Some("internal_user"));
    let customer = aggregated_reply(&app, &identity, "/customer", RANGE).await;
    let alias = aggregated_reply(&app, &identity, "/end_user", RANGE).await;
    assert_eq!(customer.status, StatusCode::FORBIDDEN);
    assert_eq!(alias.status, StatusCode::FORBIDDEN);
    assert_eq!(customer.text(), alias.text());
    assert_eq!(
        error_message(&alias),
        "Admin-only endpoint. Your user role=internal_user"
    );
}

#[tokio::test]
async fn route_user_aggregated_returns_the_page_and_its_scope() {
    let reports = Arc::new(FakeReports::default());
    let page = a_page();
    reports.set_page(page.clone());
    let app = app(Entity::User, &reports);
    let identity = caller(Some("user-1"), Some("internal_user"));
    let reply = aggregated_reply(&app, &identity, "/user", RANGE).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), serde_json::to_string(&page).unwrap());
    let calls = reports.aggregated_calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.api_key_limit, 100);
    assert!(!call.include_entity_breakdown);
    assert_eq!(call.entity_metadata, None);
    assert_eq!(call.scope.as_ref().table, DailyActivityTable::User);
    assert_eq!(
        call.scope.as_ref().entity_ids,
        Some(vec![String::from("user-1")])
    );
    assert_eq!(call.scope.as_ref().api_keys, None);
}

#[tokio::test]
async fn route_user_aggregated_keeps_the_window_and_the_key_filter() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!(
        "{RANGE}&api_key=sk-key&model=gpt-4&timezone=480&include_current_utc_day=true&user_id=user-1"
    );
    let reply = aggregated_reply(&app, &identity, "/user", &query).await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = reports.aggregated_calls();
    let scope = calls[0].scope.as_ref();
    assert_eq!(scope.entity_ids, Some(vec![String::from("user-1")]));
    assert_eq!(scope.api_keys, Some(vec![String::from("sk-key")]));
    assert_eq!(scope.model.as_deref(), Some("gpt-4"));
    assert_eq!(scope.timezone_offset_minutes, Some(480));
    assert!(scope.include_current_utc_day);
    assert_eq!(scope.exclude_entity_ids, Vec::<String>::new());
}

#[tokio::test]
async fn route_user_aggregated_accepts_a_range_over_400_days() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let reply = aggregated_reply(&app, &identity, "/user", LONG_RANGE).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reports.aggregated_calls().len(), 1);
}

#[tokio::test]
async fn route_non_user_aggregated_refuses_a_range_over_400_days() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let replies = aggregated_replies(&app, &identity, &NON_USER_PREFIXES, LONG_RANGE).await;
    assert!(
        replies
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(
        replies
            .iter()
            .all(|item| error_message(&item.reply) == "Date range must be at most 400 days")
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn route_every_search_refuses_a_range_over_400_days() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("search=sk&{LONG_RANGE}");
    let replies = search_replies(&app, &identity, &ALL_PREFIXES, &query).await;
    assert!(
        replies
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(
        replies
            .iter()
            .all(|item| error_message(&item.reply) == "Date range must be at most 400 days")
    );
    assert!(reports.search_calls().is_empty());
}

#[tokio::test]
async fn route_reversed_range_is_400_except_user_aggregated() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let accepted = aggregated_reply(&app, &identity, "/user", REVERSED_RANGE).await;
    assert_eq!(accepted.status, StatusCode::OK);
    let others = aggregated_replies(&app, &identity, &NON_USER_PREFIXES, REVERSED_RANGE).await;
    assert!(
        others
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(
        others
            .iter()
            .all(|item| error_message(&item.reply) == "end_date must be on or after start_date")
    );
    let query = format!("search=sk&{REVERSED_RANGE}");
    let searches = search_replies(&app, &identity, &ALL_PREFIXES, &query).await;
    assert!(
        searches
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(
        searches
            .iter()
            .all(|item| error_message(&item.reply) == "end_date must be on or after start_date")
    );
}

#[tokio::test]
async fn route_non_canonical_dates_answer_400_before_the_scope() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let replies = aggregated_replies(&app, &identity, &ALL_PREFIXES, BROKEN_DATES).await;
    assert!(
        replies
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(replies.iter().all(|item| {
        error_message(&item.reply) == "start_date and end_date must be valid YYYY-MM-DD dates"
    }));
    let query = format!("search=sk&{BROKEN_DATES}");
    let searches = search_replies(&app, &identity, &ALL_PREFIXES, &query).await;
    assert!(
        searches
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(searches.iter().all(|item| {
        error_message(&item.reply) == "start_date and end_date must be valid YYYY-MM-DD dates"
    }));
}

#[tokio::test]
async fn route_missing_dates_answer_400_before_the_scope() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let replies = aggregated_replies(&app, &identity, &ALL_PREFIXES, "").await;
    assert!(
        replies
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(
        replies
            .iter()
            .all(|item| error_message(&item.reply) == "Please provide start_date and end_date")
    );
    let searches = search_replies(&app, &identity, &ALL_PREFIXES, "search=sk").await;
    assert!(
        searches
            .iter()
            .all(|item| item.status == StatusCode::BAD_REQUEST)
    );
    assert!(
        searches
            .iter()
            .all(|item| error_message(&item.reply) == "Please provide start_date and end_date")
    );
}

#[tokio::test]
async fn route_user_denies_another_users_activity() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(Some("user-1"), Some("internal_user"));
    let query = format!("{RANGE}&user_id=user-2");
    let reply = aggregated_reply(&app, &identity, "/user", &query).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&reply),
        "Non-admin users can only view their own spend data."
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn route_user_denies_a_service_account() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("internal_user"));
    let reply = aggregated_reply(&app, &identity, "/user", RANGE).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        error_message(&reply),
        "Service-account keys cannot query user analytics. Use a user-bound key, or call as a proxy admin."
    );
}

#[tokio::test]
async fn route_answers_500_when_the_caller_has_no_resolved_key() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let query = format!("/user/daily/activity/aggregated?{RANGE}");
    let reply = get(&app, Some(&keyless_caller()), &query).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_message(&reply),
        "the caller's API key is not resolved"
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn route_missing_database_answers_before_any_parameter_check() {
    let app = app_without_database(Entity::User);
    let identity = caller(None, Some("proxy_admin"));
    let bad_limit = format!("{RANGE}&api_key_limit=0");
    let reply = aggregated_reply(&app, &identity, "/user", &bad_limit).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_message(&reply),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
    let bad_search_query = format!("search=&limit=0&{RANGE}");
    let bad_search = search_reply(&app, &identity, "/user", &bad_search_query).await;
    assert_eq!(bad_search.status, StatusCode::INTERNAL_SERVER_ERROR);
    let no_dates = aggregated_reply(&app, &identity, "/user", "").await;
    assert_eq!(no_dates.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_message(&no_dates),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn route_api_key_limit_accepts_its_bounds() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let one_query = format!("{RANGE}&api_key_limit=1");
    let one = aggregated_reply(&app, &identity, "/user", &one_query).await;
    assert_eq!(one.status, StatusCode::OK);
    let thousand_query = format!("{RANGE}&api_key_limit=1000");
    let thousand = aggregated_reply(&app, &identity, "/user", &thousand_query).await;
    assert_eq!(thousand.status, StatusCode::OK);
    let calls = reports.aggregated_calls();
    assert_eq!(calls[0].api_key_limit, 1);
    assert_eq!(calls[1].api_key_limit, 1000);
}

#[tokio::test]
async fn route_api_key_limit_out_of_range_is_422() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let zero = aggregated_reply(
        &app,
        &identity,
        "/user",
        &format!("{RANGE}&api_key_limit=0"),
    )
    .await;
    assert_eq!(zero.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = validation_issues(&zero);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "greater_than_equal");
    assert_eq!(
        issues[0].loc,
        [String::from("query"), String::from("api_key_limit")]
    );
    assert_eq!(issues[0].msg, "Input should be greater than or equal to 1");
    let above = aggregated_reply(
        &app,
        &identity,
        "/user",
        &format!("{RANGE}&api_key_limit=1001"),
    )
    .await;
    assert_eq!(above.status, StatusCode::UNPROCESSABLE_ENTITY);
    let above_issues = validation_issues(&above);
    assert_eq!(above_issues[0].kind, "less_than_equal");
    assert_eq!(
        above_issues[0].msg,
        "Input should be less than or equal to 1000"
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn route_api_key_limit_must_be_an_integer() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let reply = aggregated_reply(
        &app,
        &identity,
        "/user",
        &format!("{RANGE}&api_key_limit=ten"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = validation_issues(&reply);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "int_parsing");
    assert_eq!(
        issues[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
}

#[tokio::test]
async fn route_search_requires_a_fragment() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let missing = search_reply(&app, &identity, "/user", RANGE).await;
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = validation_issues(&missing);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(
        issues[0].loc,
        [String::from("query"), String::from("search")]
    );
    assert_eq!(issues[0].msg, "Field required");
    let empty = search_reply(&app, &identity, "/user", &format!("search=&{RANGE}")).await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    let empty_issues = validation_issues(&empty);
    assert_eq!(empty_issues[0].kind, "string_too_short");
    assert_eq!(
        empty_issues[0].msg,
        "String should have at least 1 character"
    );
    assert!(reports.search_calls().is_empty());
}

#[tokio::test]
async fn route_search_limit_bounds_answer_422_on_every_prefix() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let zero = format!("search=sk&limit=0&{RANGE}");
    let at_zero = search_replies(&app, &identity, &ALL_PREFIXES, &zero).await;
    assert!(
        at_zero
            .iter()
            .all(|item| item.status == StatusCode::UNPROCESSABLE_ENTITY)
    );
    assert!(
        at_zero
            .iter()
            .all(|item| validation_issues(&item.reply)[0].kind == "greater_than_equal")
    );
    let above = format!("search=sk&limit=101&{RANGE}");
    let at_above = search_replies(&app, &identity, &ALL_PREFIXES, &above).await;
    assert!(
        at_above
            .iter()
            .all(|item| item.status == StatusCode::UNPROCESSABLE_ENTITY)
    );
    assert!(
        at_above
            .iter()
            .all(|item| validation_issues(&item.reply)[0].kind == "less_than_equal")
    );
    assert!(reports.search_calls().is_empty());
}

#[tokio::test]
async fn route_malformed_entity_parameters_answer_422() {
    let reports = Arc::new(FakeReports::default());
    let app = merged_app(&reports);
    let identity = caller(None, Some("proxy_admin"));
    let zone = aggregated_reply(&app, &identity, "/user", &format!("{RANGE}&timezone=abc")).await;
    assert_eq!(zone.status, StatusCode::UNPROCESSABLE_ENTITY);
    let zone_issues = validation_issues(&zone);
    assert_eq!(zone_issues[0].kind, "int_parsing");
    assert_eq!(
        zone_issues[0].loc,
        [String::from("query"), String::from("timezone")]
    );
    let fraction =
        aggregated_reply(&app, &identity, "/team", &format!("{RANGE}&timezone=1.5")).await;
    assert_eq!(fraction.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(validation_issues(&fraction)[0].kind, "int_parsing");
    let flag = aggregated_reply(
        &app,
        &identity,
        "/user",
        &format!("{RANGE}&include_current_utc_day=perhaps"),
    )
    .await;
    assert_eq!(flag.status, StatusCode::UNPROCESSABLE_ENTITY);
    let flag_issues = validation_issues(&flag);
    assert_eq!(flag_issues[0].kind, "bool_parsing");
    assert_eq!(
        flag_issues[0].loc,
        [
            String::from("query"),
            String::from("include_current_utc_day")
        ]
    );
    assert!(reports.aggregated_calls().is_empty());
}

#[tokio::test]
async fn route_team_ignores_the_user_only_flag_parameter() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::Team, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("{RANGE}&include_current_utc_day=perhaps");
    let reply = aggregated_reply(&app, &identity, "/team", &query).await;
    assert_ne!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn route_validation_lists_entity_issues_before_the_route_parameters() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let search = format!("timezone=abc&search=&limit=0&{RANGE}");
    let reply = search_reply(&app, &identity, "/user", &search).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = validation_issues(&reply);
    assert_eq!(issues.len(), 3);
    assert_eq!(issues[0].kind, "int_parsing");
    assert_eq!(issues[0].loc[1], "timezone");
    assert_eq!(issues[1].kind, "string_too_short");
    assert_eq!(issues[1].loc[1], "search");
    assert_eq!(issues[2].kind, "greater_than_equal");
    assert_eq!(issues[2].loc[1], "limit");
    let aggregated = aggregated_reply(
        &app,
        &identity,
        "/user",
        &format!("timezone=abc&api_key_limit=0&{RANGE}"),
    )
    .await;
    let combined = validation_issues(&aggregated);
    assert_eq!(combined.len(), 2);
    assert_eq!(combined[0].loc[1], "timezone");
    assert_eq!(combined[1].loc[1], "api_key_limit");
}

#[tokio::test]
async fn route_timezone_reads_pydantic_integer_text() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let calls = resolved_calls(&app, &reports, &identity, "timezone", "480").await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(480)
    );
    let calls = resolved_calls(&app, &reports, &identity, "timezone", "-60").await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(-60)
    );
    let calls = resolved_calls(&app, &reports, &identity, "timezone", "+60").await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(60)
    );
    let calls = resolved_calls(&app, &reports, &identity, "timezone", "480.0").await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(480)
    );
    let calls = resolved_calls(&app, &reports, &identity, "timezone", "4_8_0").await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(480)
    );
    let calls = resolved_calls(
        &app,
        &reports,
        &identity,
        "timezone",
        "99999999999999999999999999",
    )
    .await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(i64::MAX)
    );
    let calls = resolved_calls(
        &app,
        &reports,
        &identity,
        "timezone",
        "-99999999999999999999999999",
    )
    .await;
    assert_eq!(
        calls.unwrap()[0].scope.as_ref().timezone_offset_minutes,
        Some(i64::MIN)
    );
    assert!(
        resolved_calls(&app, &reports, &identity, "timezone", "480.5")
            .await
            .is_none()
    );
    assert!(
        resolved_calls(&app, &reports, &identity, "timezone", "_480")
            .await
            .is_none()
    );
    assert!(
        resolved_calls(&app, &reports, &identity, "timezone", "480_")
            .await
            .is_none()
    );
    assert!(
        resolved_calls(&app, &reports, &identity, "timezone", "")
            .await
            .is_none()
    );
    assert!(
        resolved_calls(&app, &reports, &identity, "timezone", "abc")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn route_include_current_utc_day_reads_every_pydantic_literal() {
    let reports = Arc::new(FakeReports::default());
    let app = app(Entity::User, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "0").await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "off").await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "f").await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(
        &app,
        &reports,
        &identity,
        "include_current_utc_day",
        "false",
    )
    .await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "n").await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "no").await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "Off").await;
    assert!(!calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "1").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "on").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "t").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "true").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "y").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "yes").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    let calls = resolved_calls(&app, &reports, &identity, "include_current_utc_day", "yEs").await;
    assert!(calls.unwrap()[0].scope.as_ref().include_current_utc_day);
    assert!(
        resolved_calls(
            &app,
            &reports,
            &identity,
            "include_current_utc_day",
            "perhaps"
        )
        .await
        .is_none()
    );
    assert!(
        resolved_calls(&app, &reports, &identity, "include_current_utc_day", "")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn route_tag_aggregated_answers_without_a_database() {
    let reports = Arc::new(FakeReports::default());
    let page = a_page();
    reports.set_page(page.clone());
    let app = app(Entity::Tag, &reports);
    let identity = caller(None, Some("proxy_admin"));
    let reply = aggregated_reply(&app, &identity, "/tag", RANGE).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), serde_json::to_string(&page).unwrap());
    let calls = reports.aggregated_calls();
    assert!(calls[0].include_entity_breakdown);
    assert_eq!(calls[0].entity_metadata, None);
    assert_eq!(calls[0].scope.as_ref().table, DailyActivityTable::Tag);
    assert_eq!(calls[0].api_key_limit, 100);
}

#[tokio::test]
async fn route_team_aggregated_passes_the_resolved_metadata() {
    let database = Database::provision(TEAM_SEED).await;
    let reports = Arc::new(FakeReports::default());
    let page = a_page();
    reports.set_page(page.clone());
    let app = database_app(Entity::Team, database.store(), &reports);
    let identity = caller(None, Some("proxy_admin"));
    let query = format!("{RANGE}&api_key_limit=7");
    let reply = aggregated_reply(&app, &identity, "/team", &query).await;
    database.close().await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), serde_json::to_string(&page).unwrap());
    let calls = reports.aggregated_calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert!(call.include_entity_breakdown);
    assert_eq!(call.api_key_limit, 7);
    assert_eq!(call.scope.as_ref().table, DailyActivityTable::Team);
    assert_eq!(call.scope.as_ref().entity_ids, None);
    let metadata = call.entity_metadata.clone().unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["team-a"]["team_alias"],
        Json::Text(String::from("Alpha"))
    );
    assert_eq!(metadata["team-b"]["team_alias"], Json::Null);
}

// every entity's own query fields, read from one query string into its own params struct
#[test]
fn route_entity_parameters_reach_their_query_structs() {
    let mut values = BTreeMap::new();
    values.insert(String::from("start_date"), String::from("2026-09-01"));
    values.insert(String::from("end_date"), String::from("2026-09-02"));
    values.insert(String::from("model"), String::from("gpt-4"));
    values.insert(String::from("api_key"), String::from("sk-key"));
    values.insert(String::from("timezone"), String::from("60"));
    values.insert(String::from("user_id"), String::from("user-1"));
    values.insert(
        String::from("include_current_utc_day"),
        String::from("true"),
    );
    values.insert(String::from("team_ids"), String::from("team-a"));
    values.insert(String::from("exclude_team_ids"), String::from("team-b"));
    values.insert(String::from("tags"), String::from("tag-a"));
    values.insert(String::from("organization_ids"), String::from("org-a"));
    values.insert(
        String::from("exclude_organization_ids"),
        String::from("org-b"),
    );
    values.insert(String::from("end_user_ids"), String::from("end-a"));
    values.insert(String::from("exclude_end_user_ids"), String::from("end-b"));
    values.insert(String::from("agent_ids"), String::from("agent-a"));
    values.insert(String::from("exclude_agent_ids"), String::from("agent-b"));
    let mut issues = Vec::new();
    assert_eq!(
        entity_params(Entity::User, &values, &mut issues),
        EntityQueryParams::User(UserQueryParams {
            start_date: Some(String::from("2026-09-01")),
            end_date: Some(String::from("2026-09-02")),
            model: Some(String::from("gpt-4")),
            api_key_hash: Some(String::from("sk-key")),
            user_id: Some(String::from("user-1")),
            timezone: Some(60),
            include_current_utc_day: true,
        })
    );
    assert_eq!(
        entity_params(Entity::Team, &values, &mut issues),
        EntityQueryParams::Team(TeamQueryParams {
            team_ids: Some(String::from("team-a")),
            start_date: Some(String::from("2026-09-01")),
            end_date: Some(String::from("2026-09-02")),
            model: Some(String::from("gpt-4")),
            api_key_hash: Some(String::from("sk-key")),
            exclude_team_ids: Some(String::from("team-b")),
            timezone: Some(60),
        })
    );
    assert_eq!(
        entity_params(Entity::Tag, &values, &mut issues),
        EntityQueryParams::Tag(TagQueryParams {
            start_date: Some(String::from("2026-09-01")),
            end_date: Some(String::from("2026-09-02")),
            model: Some(String::from("gpt-4")),
            api_key_hash: Some(String::from("sk-key")),
            tags: Some(String::from("tag-a")),
            timezone: Some(60),
        })
    );
    assert_eq!(
        entity_params(Entity::Organization, &values, &mut issues),
        EntityQueryParams::Organization(OrganizationQueryParams {
            organization_ids: Some(String::from("org-a")),
            start_date: Some(String::from("2026-09-01")),
            end_date: Some(String::from("2026-09-02")),
            model: Some(String::from("gpt-4")),
            api_key_hash: Some(String::from("sk-key")),
            exclude_organization_ids: Some(String::from("org-b")),
            timezone: Some(60),
        })
    );
    assert_eq!(
        entity_params(Entity::Customer, &values, &mut issues),
        EntityQueryParams::Customer(CustomerQueryParams {
            end_user_ids: Some(String::from("end-a")),
            start_date: Some(String::from("2026-09-01")),
            end_date: Some(String::from("2026-09-02")),
            model: Some(String::from("gpt-4")),
            api_key_hash: Some(String::from("sk-key")),
            exclude_end_user_ids: Some(String::from("end-b")),
            timezone: Some(60),
        })
    );
    assert_eq!(
        entity_params(Entity::Agent, &values, &mut issues),
        EntityQueryParams::Agent(AgentQueryParams {
            agent_ids: Some(String::from("agent-a")),
            start_date: Some(String::from("2026-09-01")),
            end_date: Some(String::from("2026-09-02")),
            model: Some(String::from("gpt-4")),
            api_key_hash: Some(String::from("sk-key")),
            exclude_agent_ids: Some(String::from("agent-b")),
            timezone: Some(60),
        })
    );
    assert!(issues.is_empty());
}

// LiteLLM sets these two texts on the aggregated route functions; the schema reads them from B3094
#[test]
fn route_descriptions_are_litellms_function_docs() {
    let user = concat!(
        "Aggregated analytics for a user's daily activity without pagination.\n",
        "Returns the same response shape as the paginated endpoint with page metadata set to single-page.\n\n",
        "Reads daily spend records that only ever accumulate and are never affected by budget\n",
        "resets. Their total can legitimately exceed the `spend` field returned by\n",
        "`/v2/user/info`, which is a running budget counter that every budget reset sets back\n",
        "to zero (or to the overage above `max_budget` when `budget_rollover` is enabled).",
    );
    assert_eq!(USER_AGGREGATED_DESCRIPTION, user);
    let team = concat!(
        "Aggregated daily activity for teams without pagination, including per-team breakdown.\n\n",
        "One SQL GROUPING SETS pass returns every day in the range regardless of row\n",
        "volume, so callers never reassemble pages. Same response shape as the\n",
        "paginated endpoint with page metadata pinned to a single page.\n\n",
        "Args:\n",
        "    team_ids (Optional[str]): Comma-separated list of team IDs to filter by. If not provided, returns data for all teams.\n",
        "    start_date (Optional[str]): Start date for the activity period (YYYY-MM-DD).\n",
        "    end_date (Optional[str]): End date for the activity period (YYYY-MM-DD).\n",
        "    model (Optional[str]): Filter by model name.\n",
        "    api_key (Optional[str]): Filter by API key.\n",
        "    exclude_team_ids (Optional[str]): Comma-separated list of team IDs to exclude.\n",
        "    timezone (Optional[int]): Timezone offset in minutes from UTC, matching JavaScript's Date.getTimezoneOffset() convention.\n",
        "Returns:\n",
        "    SpendAnalyticsPaginatedResponse: Response containing all daily activity data for the range.",
    );
    assert_eq!(TEAM_AGGREGATED_DESCRIPTION, team);
}
