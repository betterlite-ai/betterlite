#![cfg(test)]

mod support;

use axum::http::StatusCode;
use betterlite_db::model_usage_reads::{DailyDeploymentUsage, DateUsage, Deployment, UsageWindow};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;
use rust_decimal::Decimal;

use self::support::{
    ADMIN, Detail, ErrorBody, INTERNAL_USER, InsightsBody, ModelRow, ORG_ADMIN, TasksBody, VIEWER,
    Window, app, deployment, empty, fake, get, ranked_deployments, send, sums, task, usage, window,
};

const INSIGHTS: &str = "/model-insights";
const TASKS: &str = "/model-insights/tasks";
const FORBIDDEN: &str = "Only proxy admins can view deployment-wide model insights";
const BAD_DATE: &str = "Dates must use YYYY-MM-DD";
const BAD_RANGE: &str = "Date range must be between 1 and 365 days";
const WINDOW: &str = "start_date=2026-01-10&end_date=2026-01-11";

fn names(models: &[ModelRow]) -> Vec<&str> {
    models.iter().map(|row| row.model.as_str()).collect()
}

#[rstest]
#[case::insights_post("POST", INSIGHTS, StatusCode::METHOD_NOT_ALLOWED)]
#[case::tasks_post("POST", TASKS, StatusCode::METHOD_NOT_ALLOWED)]
#[case::insights_delete("DELETE", INSIGHTS, StatusCode::METHOD_NOT_ALLOWED)]
#[case::versioned_alias("GET", "/v1/model-insights", StatusCode::NOT_FOUND)]
#[case::trailing_slash("GET", "/model-insights/", StatusCode::NOT_FOUND)]
#[case::insights_get("GET", INSIGHTS, StatusCode::OK)]
#[case::tasks_get("GET", TASKS, StatusCode::OK)]
#[tokio::test]
async fn route_paths_answer_get_and_nothing_else(
    #[case] method: &str,
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let reads = empty();
    let reply = send(app(Some(&reads)), method, path, ADMIN).await;
    assert_eq!(reply.status, expected);
}

#[rstest]
#[case::insights(INSIGHTS)]
#[case::tasks(TASKS)]
#[tokio::test]
async fn route_needs_an_authenticated_caller(#[case] path: &str) {
    let reads = empty();
    let reply = get(Some(&reads), path, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.read::<ErrorBody>().error.kind, "auth_error");
    assert_eq!(reads.windows(), Vec::<UsageWindow>::new());
}

#[rstest]
#[case::insights_org_admin(INSIGHTS, ORG_ADMIN)]
#[case::insights_internal_user(INSIGHTS, INTERNAL_USER)]
#[case::tasks_org_admin(TASKS, ORG_ADMIN)]
#[case::tasks_internal_user(TASKS, INTERNAL_USER)]
#[tokio::test]
async fn route_refuses_every_role_but_the_two_admins(
    #[case] path: &str,
    #[case] role: Option<&str>,
) {
    let reads = empty();
    let reply = get(Some(&reads), path, role).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.read::<Detail>().detail, FORBIDDEN);
    assert_eq!(reads.windows(), Vec::<UsageWindow>::new());
}

#[rstest]
#[case::insights_admin(INSIGHTS, ADMIN)]
#[case::insights_viewer(INSIGHTS, VIEWER)]
#[case::tasks_admin(TASKS, ADMIN)]
#[case::tasks_viewer(TASKS, VIEWER)]
#[tokio::test]
async fn route_admits_the_admin_and_the_read_only_admin(
    #[case] path: &str,
    #[case] role: Option<&str>,
) {
    let reads = empty();
    let reply = get(Some(&reads), &format!("{path}?{WINDOW}"), role).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reads.windows(), [window("2026-01-10", "2026-01-11")]);
}

#[tokio::test]
async fn route_insights_body_keeps_litellm_field_order_and_floats() {
    let chat = deployment("chat", "gpt-4o", "openai");
    let reads = fake(
        vec![usage(
            chat.clone(),
            sums(Decimal::new(15, 1), (100, 20), (3, 2, 1)),
        )],
        vec![DailyDeploymentUsage {
            date: "2026-01-10".to_owned(),
            usage: usage(chat, sums(Decimal::new(15, 1), (100, 20), (3, 2, 1))),
        }],
        vec![DateUsage {
            date: "2026-01-11".to_owned(),
            sums: sums(Decimal::ZERO, (0, 0), (0, 0, 0)),
        }],
        Vec::new(),
    );
    let reply = get(Some(&reads), &format!("{INSIGHTS}?{WINDOW}"), ADMIN).await;
    assert_eq!(reply.status, StatusCode::OK);
    let metric = r#""model_group":"chat","model":"gpt-4o","provider":"openai","spend":1.5,"prompt_tokens":100,"completion_tokens":20,"requests":3,"successful_requests":2,"failed_requests":1"#;
    assert_eq!(
        reply.body,
        format!(
            r#"{{"start_date":"2026-01-10","end_date":"2026-01-11","daily":[{{{metric},"date":"2026-01-10"}}],"daily_totals":[{{"date":"2026-01-11","spend":0.0,"prompt_tokens":0,"completion_tokens":0,"requests":0}}],"top_models":[{{{metric}}}]}}"#
        )
    );
}

#[tokio::test]
async fn route_tasks_body_keeps_litellm_field_order_and_floats() {
    let reads = fake(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![task(
            "classification",
            deployment("chat", "gpt-4o", "openai"),
            sums(Decimal::new(25, 1), (10, 5), (2, 2, 0)),
        )],
    );
    let reply = get(Some(&reads), &format!("{TASKS}?{WINDOW}"), ADMIN).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.body,
        r#"{"start_date":"2026-01-10","end_date":"2026-01-11","tasks":[{"task_type":"classification","label":"Classification","category":"General","value":2.5,"share":100.0,"leader":"chat","provider":"openai"}]}"#
    );
}

#[rstest]
#[case::insights(INSIGHTS)]
#[case::tasks(TASKS)]
#[tokio::test]
async fn window_role_check_comes_before_the_database_check(#[case] path: &str) {
    let reply = get(None, path, INTERNAL_USER).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.read::<Detail>().detail, FORBIDDEN);
}

#[rstest]
#[case::insights(INSIGHTS)]
#[case::tasks(TASKS)]
#[case::insights_bad_date("/model-insights?start_date=bogus")]
#[case::tasks_reversed_range("/model-insights/tasks?start_date=2026-02-01&end_date=2026-01-01")]
#[tokio::test]
async fn window_without_a_database_answers_db_not_connected_before_the_dates(#[case] uri: &str) {
    let reply = get(None, uri, VIEWER).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.read::<Detail>().detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[rstest]
#[case::slashes("start_date=2026/01/10&end_date=2026-01-11")]
#[case::empty_start("start_date=&end_date=2026-01-11")]
#[case::empty_end("start_date=2026-01-10&end_date=")]
#[case::month_thirteen("start_date=2026-13-01&end_date=2026-01-11")]
#[case::february_thirtieth("start_date=2026-02-30&end_date=2026-03-11")]
#[case::year_zero("start_date=0000-01-01&end_date=2026-01-11")]
#[case::timestamp("start_date=2026-01-10T00:00:00&end_date=2026-01-11")]
#[case::single_digit_month("start_date=2026-1-10&end_date=2026-01-11")]
#[case::leading_space("start_date=%202026-01-10&end_date=2026-01-11")]
#[case::bad_end_before_bad_start("start_date=bogus&end_date=bogus")]
#[case::week_fifty_three_of_a_short_year("start_date=2025-W53&end_date=2026-01-11")]
#[tokio::test]
async fn window_refuses_a_date_fromisoformat_rejects(#[case] query: &str) {
    let reads = empty();
    let reply = get(Some(&reads), &format!("{INSIGHTS}?{query}"), ADMIN).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.read::<Detail>().detail, BAD_DATE);
    assert_eq!(reads.windows(), Vec::<UsageWindow>::new());
}

#[rstest]
#[case::basic("20260110", "2026-01-10")]
#[case::week_day("2026-W02-6", "2026-01-10")]
#[case::basic_week_day("2026W026", "2026-01-10")]
#[case::week_monday("2026-W02", "2026-01-05")]
#[tokio::test]
async fn window_reads_the_basic_and_week_forms_fromisoformat_accepts(
    #[case] start: &str,
    #[case] expected: &str,
) {
    let reads = empty();
    let uri = format!("{TASKS}?start_date={start}&end_date=2026-01-11");
    let reply = get(Some(&reads), &uri, ADMIN).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.read::<Window>().start_date, expected);
    assert_eq!(reads.windows(), [window(expected, "2026-01-11")]);
}

#[rstest]
#[case::reversed("start_date=2026-01-11&end_date=2026-01-10")]
#[case::span_of_365_days("start_date=2025-01-01&end_date=2026-01-01")]
#[case::span_past_a_year("start_date=2024-01-01&end_date=2026-01-01")]
#[tokio::test]
async fn window_refuses_a_reversed_or_365_day_range(#[case] query: &str) {
    let reads = empty();
    let reply = get(Some(&reads), &format!("{INSIGHTS}?{query}"), ADMIN).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.read::<Detail>().detail, BAD_RANGE);
}

#[rstest]
#[case::single_day("2026-01-10", "2026-01-10")]
#[case::span_of_364_days("2025-01-02", "2026-01-01")]
#[tokio::test]
async fn window_accepts_a_single_day_and_a_364_day_span(#[case] start: &str, #[case] end: &str) {
    let reads = empty();
    let uri = format!("{INSIGHTS}?start_date={start}&end_date={end}");
    let reply = get(Some(&reads), &uri, ADMIN).await;
    assert_eq!(reply.status, StatusCode::OK);
    let dates = reply.read::<Window>();
    assert_eq!(dates.start_date, start);
    assert_eq!(dates.end_date, end);
    assert_eq!(reads.windows(), [window(start, end)]);
}

#[rstest]
#[case::insights_today(INSIGHTS, "2025-03-16", "2026-03-15")]
#[case::tasks_today(TASKS, "2025-03-16", "2026-03-15")]
#[case::insights_given_end("/model-insights?end_date=2026-01-10", "2025-01-11", "2026-01-10")]
#[case::tasks_given_start(
    "/model-insights/tasks?start_date=2026-03-01",
    "2026-03-01",
    "2026-03-15"
)]
#[tokio::test]
async fn window_defaults_to_today_in_utc_and_364_days_before_the_end(
    #[case] uri: &str,
    #[case] start: &str,
    #[case] end: &str,
) {
    let reads = empty();
    let reply = get(Some(&reads), uri, ADMIN).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reads.windows(), [window(start, end)]);
}

#[tokio::test]
async fn window_default_start_before_year_one_is_an_unhandled_error() {
    let reads = empty();
    let reply = get(Some(&reads), "/model-insights?end_date=0001-06-01", ADMIN).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let error = reply.read::<ErrorBody>().error;
    assert_eq!(error.message, "Internal server error");
    assert_eq!(error.kind, "internal_server_error");
    let explicit = get(
        Some(&reads),
        "/model-insights?start_date=0001-01-01&end_date=0001-06-01",
        ADMIN,
    )
    .await;
    assert_eq!(explicit.status, StatusCode::OK);
}

#[rstest]
#[case::insights_unknown("/model-insights?metric=latency")]
#[case::tasks_unknown("/model-insights/tasks?metric=latency")]
#[case::empty("/model-insights?metric=")]
#[case::capitalized("/model-insights/tasks?metric=Spend")]
#[case::last_value_counts("/model-insights?metric=tokens&metric=cost")]
#[tokio::test]
async fn window_refuses_an_unknown_metric_before_the_role_and_database(#[case] uri: &str) {
    let reply = get(None, uri, INTERNAL_USER).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"literal_error","loc":["query","metric"],"msg":"Input should be 'requests', 'spend' or 'tokens'"}]}"#
    );
}

#[tokio::test]
async fn window_metric_defaults_to_tokens_for_models_and_spend_for_tasks() {
    let spender = deployment("spend", "big-spender", "openai");
    let talker = deployment("tokens", "big-talker", "openai");
    let spend_heavy = sums(Decimal::new(9, 0), (1, 1), (1, 1, 0));
    let token_heavy = sums(Decimal::new(1, 0), (500, 500), (1, 1, 0));
    let reads = fake(
        vec![
            usage(spender.clone(), spend_heavy),
            usage(talker.clone(), token_heavy),
        ],
        Vec::new(),
        Vec::new(),
        vec![
            task("translation", talker, token_heavy),
            task("summarization", spender, spend_heavy),
        ],
    );
    let models = get(Some(&reads), INSIGHTS, ADMIN)
        .await
        .read::<InsightsBody>();
    assert_eq!(names(&models.top_models), ["big-talker", "big-spender"]);
    let tasks = get(Some(&reads), TASKS, ADMIN)
        .await
        .read::<TasksBody>()
        .tasks;
    assert_eq!(tasks[0].task_type, "summarization");
    assert_eq!(tasks[0].value.to_string(), "9.0");
    let by_tokens = get(Some(&reads), "/model-insights/tasks?metric=tokens", ADMIN)
        .await
        .read::<TasksBody>()
        .tasks;
    assert_eq!(by_tokens[0].task_type, "translation");
}

#[rstest]
#[case::requests("requests", ["m11", "m10", "m9", "m8", "m7", "m6", "m5", "m4", "m3", "m2"])]
#[case::spend("spend", ["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7", "m8", "m9"])]
#[case::tokens("tokens", ["m7", "m2", "m9", "m4", "m11", "m6", "m1", "m8", "m3", "m10"])]
#[tokio::test]
async fn insights_keep_the_ten_top_models_by_the_metric(
    #[case] metric: &str,
    #[case] expected: [&str; 10],
) {
    let reads = fake(ranked_deployments(), Vec::new(), Vec::new(), Vec::new());
    let uri = format!("{INSIGHTS}?{WINDOW}&metric={metric}");
    let body = get(Some(&reads), &uri, ADMIN).await.read::<InsightsBody>();
    assert_eq!(names(&body.top_models), expected);
    let asked: Vec<Vec<String>> = reads
        .daily_requests()
        .iter()
        .map(|listed| listed.iter().map(|entry| entry.model.clone()).collect())
        .collect();
    assert_eq!(asked, [expected]);
}

#[tokio::test]
async fn insights_ties_keep_the_order_of_the_read() {
    let even = sums(Decimal::ONE, (5, 5), (1, 1, 0));
    let reads = fake(
        vec![
            usage(deployment("g", "first", "openai"), even),
            usage(deployment("g", "second", "openai"), even),
            usage(
                deployment("g", "top", "openai"),
                sums(Decimal::ONE, (6, 5), (1, 1, 0)),
            ),
            usage(deployment("g", "third", "openai"), even),
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let body = get(Some(&reads), INSIGHTS, ADMIN)
        .await
        .read::<InsightsBody>();
    assert_eq!(names(&body.top_models), ["top", "first", "second", "third"]);
}

#[tokio::test]
async fn insights_daily_read_asks_for_each_whole_top_triple() {
    let openai = deployment("chat", "gpt-4o", "openai");
    let azure = deployment("chat", "gpt-4o", "azure");
    let reads = fake(
        vec![
            usage(openai.clone(), sums(Decimal::ONE, (1, 0), (2, 2, 0))),
            usage(azure.clone(), sums(Decimal::ONE, (1, 0), (1, 1, 0))),
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let reply = get(Some(&reads), &format!("{INSIGHTS}?metric=requests"), ADMIN).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reads.daily_requests(), [vec![openai, azure]]);
}

#[tokio::test]
async fn insights_skip_the_daily_read_without_models_and_still_total_each_day() {
    let reads = fake(
        Vec::new(),
        vec![DailyDeploymentUsage {
            date: "2026-01-10".to_owned(),
            usage: usage(
                deployment("never", "read", "openai"),
                sums(Decimal::ONE, (1, 1), (1, 1, 0)),
            ),
        }],
        vec![DateUsage {
            date: "2026-01-10".to_owned(),
            sums: sums(Decimal::new(75, 2), (30, 4), (6, 5, 1)),
        }],
        Vec::new(),
    );
    let reply = get(Some(&reads), &format!("{INSIGHTS}?{WINDOW}"), ADMIN).await;
    assert_eq!(reads.daily_requests(), Vec::<Vec<Deployment>>::new());
    assert_eq!(
        reply.body,
        r#"{"start_date":"2026-01-10","end_date":"2026-01-11","daily":[],"daily_totals":[{"date":"2026-01-10","spend":0.75,"prompt_tokens":30,"completion_tokens":4,"requests":6}],"top_models":[]}"#
    );
}

#[tokio::test]
async fn insights_daily_totals_come_from_their_own_read() {
    let reads = fake(
        ranked_deployments(),
        vec![DailyDeploymentUsage {
            date: "2026-01-10".to_owned(),
            usage: usage(
                deployment("ranked", "m11", "openai"),
                sums(Decimal::ONE, (6, 1), (11, 11, 0)),
            ),
        }],
        vec![DateUsage {
            date: "2026-01-10".to_owned(),
            sums: sums(Decimal::new(66, 0), (50, 6), (66, 66, 0)),
        }],
        Vec::new(),
    );
    let body = get(Some(&reads), &format!("{INSIGHTS}?metric=requests"), ADMIN)
        .await
        .read::<InsightsBody>();
    assert_eq!(body.daily.len(), 1);
    assert_eq!(body.daily[0].model, "m11");
    assert_eq!(body.daily[0].date.as_deref(), Some("2026-01-10"));
    assert_eq!(body.daily_totals[0].requests, 66);
    assert_eq!(body.daily_totals[0].spend.to_string(), "66.0");
}

#[tokio::test]
async fn tasks_order_by_total_with_share_leader_and_provider() {
    let counts = (1, 1, 0);
    let openai = deployment("chat", "gpt-4o", "openai");
    let azure = deployment("chat", "gpt-4o", "azure");
    let ollama = deployment("misc", "llama", "ollama");
    let anthropic = deployment("code", "claude", "anthropic");
    let reads = fake(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![
            task("classification", openai, sums(Decimal::ONE, (1, 0), counts)),
            task(
                "classification",
                azure,
                sums(Decimal::new(3, 0), (1, 0), counts),
            ),
            task("custom-work", ollama, sums(Decimal::ZERO, (1, 0), counts)),
            task(
                "data_extraction",
                anthropic,
                sums(Decimal::new(6, 0), (1, 0), counts),
            ),
        ],
    );
    let reply = get(Some(&reads), &format!("{TASKS}?{WINDOW}"), ADMIN).await;
    let tasks = [
        r#"{"task_type":"data_extraction","label":"Data Extraction","category":"Data","value":6.0,"share":60.0,"leader":"code","provider":"anthropic"}"#,
        r#"{"task_type":"classification","label":"Classification","category":"General","value":4.0,"share":40.0,"leader":"chat","provider":"azure"}"#,
        r#"{"task_type":"custom-work","label":"Uncategorized","category":"General","value":0.0,"share":0.0,"leader":"misc","provider":"ollama"}"#,
    ]
    .join(",");
    assert_eq!(
        reply.body,
        format!(r#"{{"start_date":"2026-01-10","end_date":"2026-01-11","tasks":[{tasks}]}}"#)
    );
}

#[tokio::test]
async fn tasks_with_a_zero_grand_total_share_nothing() {
    let idle = sums(Decimal::ZERO, (0, 0), (0, 0, 0));
    let reads = fake(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![
            task("uncategorized", deployment("idle", "first", "openai"), idle),
            task("uncategorized", deployment("idle", "second", "azure"), idle),
        ],
    );
    let reply = get(Some(&reads), &format!("{TASKS}?{WINDOW}"), ADMIN).await;
    assert_eq!(
        reply.body,
        r#"{"start_date":"2026-01-10","end_date":"2026-01-11","tasks":[{"task_type":"uncategorized","label":"Uncategorized","category":"General","value":0.0,"share":0.0,"leader":"idle","provider":"openai"}]}"#
    );
}

#[tokio::test]
async fn tasks_ties_keep_first_seen_order_and_the_first_leader() {
    let one = sums(Decimal::ONE, (1, 0), (1, 1, 0));
    let reads = fake(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![
            task("translation", deployment("first-group", "a", "openai"), one),
            task(
                "summarization",
                deployment("only-group", "b", "openai"),
                sums(Decimal::new(2, 0), (1, 0), (1, 1, 0)),
            ),
            task("translation", deployment("later-group", "c", "azure"), one),
        ],
    );
    let tasks = get(Some(&reads), TASKS, ADMIN)
        .await
        .read::<TasksBody>()
        .tasks;
    assert_eq!(tasks[0].task_type, "translation");
    assert_eq!(tasks[0].leader, "first-group");
    assert_eq!(tasks[0].provider, "openai");
    assert_eq!(tasks[1].task_type, "summarization");
    assert_eq!(tasks[1].share.to_string(), "50.0");
}

#[rstest]
#[case::requests("requests", "4.0")]
#[case::spend("spend", "1.25")]
#[case::tokens("tokens", "10.0")]
#[tokio::test]
async fn tasks_value_follows_the_metric(#[case] metric: &str, #[case] expected: &str) {
    let reads = fake(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![task(
            "summarization",
            deployment("chat", "gpt-4o", "openai"),
            sums(Decimal::new(125, 2), (7, 3), (4, 3, 1)),
        )],
    );
    let tasks = get(Some(&reads), &format!("{TASKS}?metric={metric}"), ADMIN)
        .await
        .read::<TasksBody>()
        .tasks;
    assert_eq!(tasks[0].value.to_string(), expected);
    assert_eq!(tasks[0].share.to_string(), "100.0");
}

#[tokio::test]
async fn oneshot_serves_both_routes_over_the_module_router_and_fake_reads() {
    let chat = deployment("chat", "gpt-4o", "openai");
    let used = sums(Decimal::ONE, (2, 1), (1, 1, 0));
    let reads = fake(
        vec![usage(chat.clone(), used)],
        Vec::new(),
        Vec::new(),
        vec![task("conversation", chat, used)],
    );
    let insights = send(
        app(Some(&reads)),
        "GET",
        &format!("{INSIGHTS}?{WINDOW}"),
        VIEWER,
    )
    .await;
    assert_eq!(insights.status, StatusCode::OK);
    assert_eq!(
        names(&insights.read::<InsightsBody>().top_models),
        ["gpt-4o"]
    );
    let tasks = send(
        app(Some(&reads)),
        "GET",
        &format!("{TASKS}?{WINDOW}"),
        VIEWER,
    )
    .await;
    assert_eq!(tasks.status, StatusCode::OK);
    assert_eq!(tasks.read::<TasksBody>().tasks[0].label, "Conversation");
    assert_eq!(
        reads.windows(),
        [
            window("2026-01-10", "2026-01-11"),
            window("2026-01-10", "2026-01-11")
        ]
    );
}
