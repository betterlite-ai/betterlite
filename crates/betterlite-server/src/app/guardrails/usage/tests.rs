#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_guardrails::guardrails::usage_projections::response::{
    EMPTY_OVERVIEW, UsageOverviewResponse,
};
use betterlite_server_guardrails::guardrails::usage_projections::status::UsageTrend;
use betterlite_server_ops::tool_reports::logs::LogPagination;
use chrono::{NaiveDateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::Dashboard;
use super::errors::UsageError;
use super::logs::{IndexRow, Spend, input, project, snippet};
use super::pages::{Filter, Page};
use crate::auth::route_match::admit;
use crate::routes::tests::{router, state_for};
use crate::server::{chat_setup::chat_executor, shared_state::shared};
use crate::state::ServerState;

const CONFIG: &str = "
general_settings: {master_key: oracle-master}
guardrails:
  - guardrail_name: tools
    guardrail_id: fixed
    guardrail_info: {description: Check calls, type: Custom}
    litellm_params: {guardrail: tool_policy, mode: pre_call}
";
const WINDOW: &str = "?start_date=2026-03-08&end_date=2026-03-09";

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap()
}

async fn get(app: &Router, path: &str, status: StatusCode) -> String {
    let request = Request::get(path)
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(actual, status, "{text}");
    text
}

#[rstest]
#[case::overview("/guardrails/usage/overview")]
#[case::detail("/guardrails/usage/detail/fixed")]
#[case::logs("/guardrails/usage/logs")]
#[case::policies("/policies/usage/overview")]
#[tokio::test]
async fn requires_key(#[case] path: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let request = Request::get(path).body(Body::empty()).unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn admits_only_usage_routes() {
    admit("/guardrails/usage/overview", "GET").unwrap();
    admit("/guardrails/usage/detail/example", "GET").unwrap();
    admit("/guardrails/usage/logs", "GET").unwrap();
    admit("/policies/usage/overview", "GET").unwrap();
    admit("/guardrails/usage/detail/example/other", "GET").unwrap_err();
    admit("/policies/usage/logs", "GET").unwrap_err();
}

#[tokio::test]
async fn no_database_precedes_window() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let empty = serde_json::to_string(&EMPTY_OVERVIEW).unwrap();
    let overview = "/guardrails/usage/overview?start_date=x";
    let policies = "/policies/usage/overview?end_date=x";
    let detail = "/guardrails/usage/detail/fixed?start_date=x";
    assert_eq!(get(&app, overview, StatusCode::OK).await, empty);
    assert_eq!(get(&app, policies, StatusCode::OK).await, empty);
    let response = get(&app, detail, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(response, r#"{"detail":"Prisma client not initialized"}"#);
}

#[tokio::test]
async fn no_database_pagination() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let logs = "/guardrails/usage/logs";
    let default_page = get(&app, &format!("{logs}?guardrail_id=x"), StatusCode::OK).await;
    assert_eq!(
        default_page,
        r#"{"logs":[],"total":0,"page":1,"page_size":50}"#
    );
    let last = get(
        &app,
        &format!("{logs}?page=2&page_size=100"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(last, r#"{"logs":[],"total":0,"page":2,"page_size":100}"#);
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let invalid = get(&app, &format!("{logs}?page=0&page_size=101"), status).await;
    assert!(invalid.contains("greater_than_equal"));
    assert!(invalid.contains("less_than_equal"));
    let zero = get(&app, &format!("{logs}?page_size=0"), status).await;
    assert!(zero.contains("page_size"));
}

#[tokio::test]
async fn http_error_retains_status_and_detail() {
    let server = state_for(&config());
    let state = Dashboard {
        runtime: Arc::clone(&server.shared.guardrails.runtime),
        server,
        database: None,
        now: Utc::now,
    };
    let response = UsageError::Unknown.proxy(&state);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains(r#""message":"Guardrail not found""#));
    assert!(body.contains(r#""code":"404""#));
}

#[test]
fn index_predicates() {
    let mut filter = Filter {
        ids: Vec::new(),
        policy: Some("p"),
        start: None,
        end: None,
    };
    assert_eq!(filter.predicate(), "cardinality($1::text[])=0");
    filter.ids.push("id".to_owned());
    assert_eq!(filter.predicate(), "guardrail_id=($1::text[])[1]");
    filter.ids.push("name".to_owned());
    assert_eq!(filter.predicate(), "guardrail_id=ANY($1::text[])");
}

fn spend(text: &str) -> Spend {
    Spend {
        start: NaiveDateTime::default(),
        model: "model".to_owned(),
        metadata: Some(text.to_owned()),
        messages: None,
        request: None,
        response: None,
    }
}

#[test]
fn lookahead_and_index_order() {
    let page = Page::from(LogPagination {
        page: 3,
        page_size: 4,
    });
    assert_eq!((page.skip, page.take), (8, 5));
    let index = ["z", "missing", "a"].map(|id| IndexRow {
        request_id: id.to_owned(),
        guardrail_id: "tools".to_owned(),
    });
    let rows = BTreeMap::from([
        ("a".to_owned(), spend("broken")),
        (
            "z".to_owned(),
            spend(
                r#"{"guardrail_information":[
          {"guardrail_name":"tools","guardrail_status":"not_run"},
          {"guardrail_id":"tools","guardrail_status":"passed"},
          {"guardrail_id":"tools","guardrail_status":"error","risk_score":0.126,"guardrail_response":{"why":1}},
          {"guardrail_id":"other","guardrail_name":"tools","guardrail_status":"blocked"}]}"#,
            ),
        ),
    ]);
    let logs = project(&index, &rows, None);
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0].id, "z");
    assert_eq!(logs[0].action, "flagged");
    assert_eq!(logs[0].score, Some(0.13_f64));
    assert_eq!(logs[0].reason.as_deref(), Some(r#"{"why":1}"#));
    assert_eq!(logs[1].id, "a");
    assert_eq!(logs[1].action, "passed");
    assert_eq!(logs[1].latency_ms, None);
}

#[rstest]
#[case::bare("null", None)]
#[case::empty("{}", None)]
#[case::list(r#"[{"content":"hi"},"x",{"content":4}]"#, Some("hi x 4"))]
#[case::object(r#"{"x":true}"#, Some(r#"{"x":true}"#))]
fn snippets(#[case] text: &str, #[case] expected: Option<&str>) {
    assert_eq!(
        snippet(&serde_json::from_str(text).unwrap()).as_deref(),
        expected
    );
}

#[test]
fn character_boundaries() {
    let full = "\u{754c}".repeat(200);
    assert_eq!(snippet(&JsonData::String(full.clone())), Some(full.clone()));
    assert_eq!(
        snippet(&JsonData::String(format!("{full}x"))),
        Some(format!("{full}..."))
    );
}

#[rstest]
#[case::top(r#"{"messages":"top","body":{"messages":"body"}}"#, "top")]
#[case::null(r#"{"messages":null,"body":{"messages":"body"}}"#, "body")]
#[case::encoded(r#""{\"messages\":\"nested\"}""#, "nested")]
#[case::bad(r#""raw""#, "raw")]
#[case::whole(r#"{"model":"chat"}"#, r#"{"model":"chat"}"#)]
fn input_fallbacks(#[case] raw: &str, #[case] expected: &str) {
    let mut row = spend("");
    row.request = Some(serde_json::from_str(raw).unwrap());
    assert_eq!(input(&row).as_deref(), Some(expected));
}

#[test]
fn passed_beats_not_run_and_keeps_zero() {
    let reason = "\u{6587}".repeat(501);
    let text = format!(
        r#"{{"guardrail_information":[
        {{"guardrail_id":"tools","guardrail_status":"not_run"}},
        {{"guardrail_id":"tools","confidence_score":0,"risk_score":1,"duration":0.0025,"guardrail_response":"{reason}"}}
    ]}}"#
    );
    let index = [IndexRow {
        request_id: "id".to_owned(),
        guardrail_id: "tools".to_owned(),
    }];
    let rows = BTreeMap::from([("id".to_owned(), spend(&text))]);
    let logs = project(&index, &rows, Some("passed"));
    assert_eq!(logs[0].reason, Some("\u{6587}".repeat(500)));
    assert_eq!(logs[0].score, Some(0.0_f64));
    assert_eq!(logs[0].latency_ms, Some(2.0_f64));
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database(seed: &str) -> (PostgresFixture, Pool, Router) {
    let url = Environment::parse_from(["usage"])
        .url
        .map(SecretString::from);
    let schema = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), schema)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    pool.get().await.unwrap().batch_execute(seed).await.unwrap();
    let loaded = config();
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.db = Some(Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    }));
    memory
        .environment
        .insert("DEFAULT_MAX_RECURSE_DEPTH".to_owned(), "0".to_owned());
    let state = ServerState::new(&loaded, Arc::new(executor), Arc::new(memory));
    register(&state).await;
    (
        fixture,
        pool,
        router(Arc::new(state), Router::new(), Router::new()),
    )
}

async fn register(state: &ServerState) {
    let entry = state.config.sections.guardrail_params.guardrails[0].clone();
    initialize_guardrail(
        state.shared.guardrails.runtime.handler(),
        entry,
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap();
}

const METRICS: &str = r#"
INSERT INTO "LiteLLM_DailyGuardrailMetrics" (guardrail_id,date,requests_evaluated,passed_count,blocked_count,updated_at) VALUES
 ('tools','2026-02-28',100,100,0,now()), ('tools','2026-03-01',2,0,2,now()),
 ('fixed','2026-03-07',1,1,0,now()), ('tools','2026-03-09',2,1,1,now()),
 ('fixed','2026-03-09',1,1,0,now()), ('tools','2026-03-08',3,2,1,now()),
 ('orphan','2026-03-08',1,1,0,now()), ('tools','2026-03-10',80,0,80,now());
INSERT INTO "LiteLLM_DailyGuardrailUsageUnits" (guardrail_id,date,team_id,api_key,usage_unit,units,cost,untracked_units,updated_at) VALUES
 ('fixed','2026-03-09','red','hash','calls',2,0.12,1,now()),
 ('tools','2026-03-08','red','hash','calls',3,null,0,now()),
 ('other','2026-03-08','blue','other','calls',5,0.1,0,now()),
 ('fixed','2026-03-07','red','hash','calls',30,1,0,now());
INSERT INTO "LiteLLM_PolicyTable" (policy_id,policy_name,updated_at) VALUES ('p','review',now());
INSERT INTO "LiteLLM_DailyPolicyMetrics" (policy_id,date,requests_evaluated,blocked_count,updated_at) VALUES
 ('p','2026-03-07',5,1,now()), ('p','2026-03-08',3,1,now());
"#;

#[tokio::test]
async fn postgres_overviews() {
    let (fixture, pool, app) = database(METRICS).await;
    let path = format!("/guardrails/usage/overview{WINDOW}");
    let body = get(&app, &path, StatusCode::OK).await;
    let result: UsageOverviewResponse = serde_json::from_str(&body).unwrap();
    assert_eq!((result.total_requests, result.total_blocked), (7, 2));
    assert!(body.contains(r#""passRate":71.4"#));
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0].id, "fixed");
    assert_eq!(result.rows[0].requests_evaluated, 5);
    assert_eq!(result.rows[0].usage_units["calls"], 3);
    assert_eq!(result.rows[0].trend, UsageTrend::Down);
    assert_eq!(result.rows[1].id, "orphan");
    assert_eq!(result.chart[0].passed, 3);
    assert_eq!(result.total_usage_units["calls"], 10);
    assert_eq!(result.total_untracked_usage_units["calls"], 4);
    assert!(body.contains(r#""totalCost":0.22"#));
    let policies = get(
        &app,
        &format!("/policies/usage/overview{WINDOW}"),
        StatusCode::OK,
    )
    .await;
    assert!(policies.contains(r#""name":"review""#));
    assert!(policies.contains(r#""trend":"up""#));
    assert!(policies.contains(
        r#""passRate":66.7,"totalUsageUnits":{},"totalCost":null,"totalUntrackedUsageUnits":{}"#
    ));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_first_week() {
    let (fixture, pool, app) = database(
        r#"
        INSERT INTO "LiteLLM_DailyGuardrailMetrics" (guardrail_id,date,requests_evaluated,blocked_count,updated_at)
        VALUES ('tools','0000-12-25',1,1,now());
        INSERT INTO "LiteLLM_PolicyTable" (policy_id,policy_name,updated_at) VALUES ('p','review',now());
        INSERT INTO "LiteLLM_DailyPolicyMetrics" (policy_id,date,requests_evaluated,blocked_count,updated_at)
        VALUES ('p','0000-12-25',1,1,now());
        "#,
    )
    .await;
    let window = "?start_date=0001-01-01&end_date=0001-01-01";
    let guardrails = format!("/guardrails/usage/overview{window}");
    let policies = format!("/policies/usage/overview{window}");
    let detail = format!("/guardrails/usage/detail/fixed{window}");
    let trend = r#""trend":"down""#;
    assert!(get(&app, &guardrails, StatusCode::OK).await.contains(trend));
    assert!(get(&app, &policies, StatusCode::OK).await.contains(trend));
    let body = get(&app, &detail, StatusCode::OK).await;
    assert!(body.contains(trend));
    assert!(body.contains(r#""requestsEvaluated":0,"failRate":0.0"#));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_detail() {
    let (fixture, pool, app) = database(METRICS).await;
    let path = format!("/guardrails/usage/detail/fixed{WINDOW}");
    let body = get(&app, &path, StatusCode::OK).await;
    assert!(body.contains(r#""guardrail_name":"tools","type":"Custom","provider":"tool_policy","requestsEvaluated":6,"failRate":33.3"#));
    assert!(body.contains(r#""avgScore":null,"avgLatency":null,"status":"critical","trend":"down","description":"Check calls""#));
    assert!(body.contains(r#""time_series":[{"date":"2026-03-08","passed":2,"blocked":1,"score":null},{"date":"2026-03-09","passed":2,"blocked":1,"score":null}]"#));
    assert!(body.contains(r#""usage_units":{"calls":5},"usage_units_daily":[{"date":"2026-03-08","units":{"calls":3},"cost":null},{"date":"2026-03-09","units":{"calls":2},"cost":0.12}]"#));
    assert!(body.contains(
        r#""usage_units_by_team":{"red":{"calls":5}},"usage_units_by_key":{"hash":{"calls":5}}"#
    ));
    assert!(body.contains(r#""cost":0.12,"cost_by_unit":{"calls":0.12},"cost_by_team":{"red":0.12},"cost_by_key":{"hash":0.12}"#));
    assert!(body.contains(r#""untracked_usage_units":{"calls":4},"untracked_usage_units_by_team":{"red":{"calls":4}},"untracked_usage_units_by_key":{"hash":{"calls":4}}"#));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_precedence() {
    let (fixture, pool, app) = database(
        r#"
    INSERT INTO "LiteLLM_GuardrailsTable" (guardrail_id,guardrail_name,litellm_params,updated_at)
    VALUES ('fixed','database','{}',now());
    DROP TABLE "LiteLLM_DailyGuardrailUsageUnits";
    "#,
    )
    .await;
    let overview = get(&app, "/guardrails/usage/overview", StatusCode::OK).await;
    assert!(overview.contains(r#""name":"database""#));
    assert!(!overview.contains("tools"));
    assert!(overview.contains(r#""passRate":100.0"#));
    let detail = get(&app, "/guardrails/usage/detail/fixed", StatusCode::OK).await;
    assert!(detail.contains(r#""guardrail_name":"database","type":"Guardrail","provider":"Unknown","requestsEvaluated":0,"failRate":0.0"#));
    let unknown = "/guardrails/usage/detail/missing";
    assert_eq!(
        get(&app, unknown, StatusCode::NOT_FOUND).await,
        r#"{"detail":"Guardrail not found"}"#
    );
    let malformed = format!("{unknown}?start_date=x");
    let bad = get(&app, &malformed, StatusCode::BAD_REQUEST).await;
    assert!(bad.contains("YYYY-MM-DD"));
    let invalid = get(
        &app,
        "/policies/usage/overview?end_date=x",
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(invalid, bad);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_stored_guardrail_fields() {
    let (fixture, pool, app) = database(
        r#"
        INSERT INTO "LiteLLM_GuardrailsTable"
            (guardrail_id, guardrail_name, litellm_params, guardrail_info, updated_at)
        VALUES ('object', 'one', '{"guardrail":"tool_policy"}',
                '{"type":"Tool","description":"check"}', now()),
               ('encoded', 'two', to_jsonb('{"guardrail":"tool_policy"}'::text),
                to_jsonb('{"type":"Tool","description":"check"}'::text), now());
        "#,
    )
    .await;
    let object = get(&app, "/guardrails/usage/detail/object", StatusCode::OK).await;
    assert!(object.contains(r#""type":"Tool","provider":"tool_policy""#));
    assert!(object.contains(r#""description":"check""#));
    let encoded = get(&app, "/guardrails/usage/detail/encoded", StatusCode::OK).await;
    assert!(encoded.contains(r#""type":"Guardrail","provider":"Unknown""#));
    assert!(encoded.contains(r#""description":null"#));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_units_column_error() {
    let sql = r#"ALTER TABLE "LiteLLM_DailyGuardrailUsageUnits" DROP COLUMN date"#;
    let (fixture, pool, app) = database(sql).await;
    let policies = get(&app, "/policies/usage/overview", StatusCode::OK).await;
    assert_eq!(policies, serde_json::to_string(&EMPTY_OVERVIEW).unwrap());
    let failure = get(
        &app,
        "/guardrails/usage/overview",
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(failure.contains(r#""type":"internal_server_error","param":null,"code":"500""#));
    pool.close();
    fixture.close_async().await.unwrap();
}

const DB_OUTAGE: &str = r#""type":"no_db_connection","param":"None","code":"503""#;
const DETAIL_FAILURE: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

#[tokio::test]
async fn postgres_detail_errors() {
    let (fixture, pool, app) = database(r#"DROP TABLE "LiteLLM_DailyGuardrailMetrics""#).await;
    let path = format!("/guardrails/usage/detail/fixed{WINDOW}");
    let failure = get(&app, &path, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(failure, DETAIL_FAILURE);
    pool.close();
    let disconnected = get(&app, &path, StatusCode::SERVICE_UNAVAILABLE).await;
    assert!(disconnected.contains(DB_OUTAGE));
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::connection(
    "08006",
    "connection failure",
    StatusCode::SERVICE_UNAVAILABLE,
    DB_OUTAGE
)]
#[case::stale_plan(
    "0A000",
    "Postgres: Cached Plan Must Not Change Result Type",
    StatusCode::SERVICE_UNAVAILABLE,
    DB_OUTAGE
)]
#[case::other_feature(
    "0A000",
    "unsupported operation",
    StatusCode::INTERNAL_SERVER_ERROR,
    DETAIL_FAILURE
)]
#[tokio::test]
async fn postgres_detail_query_error(
    #[case] code: &str,
    #[case] message: &str,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let sql = format!(
        r#"
        DROP TABLE "LiteLLM_DailyGuardrailMetrics";
        CREATE FUNCTION read_requests() RETURNS bigint AS $$
        BEGIN
            RAISE EXCEPTION '{message}' USING ERRCODE = '{code}';
        END;
        $$ LANGUAGE plpgsql;
        CREATE VIEW "LiteLLM_DailyGuardrailMetrics" AS
        SELECT 'fixed'::text AS guardrail_id, '2026-03-08'::text AS date,
               read_requests() AS requests_evaluated, 0::bigint AS passed_count,
               0::bigint AS blocked_count, 0::bigint AS flagged_count;
    "#
    );
    let (fixture, pool, app) = database(&sql).await;
    let path = format!("/guardrails/usage/detail/fixed{WINDOW}");
    let body = get(&app, &path, status).await;
    assert!(body.contains(expected), "{body}");
    pool.close();
    fixture.close_async().await.unwrap();
}

const INDEX: &str = r#"
INSERT INTO "LiteLLM_SpendLogGuardrailIndex" VALUES
 ('first','tools','a','2026-03-08 23:59:59'), ('second','fixed','a','2026-03-08'),
 ('third','fixed','b','2026-03-07'), ('other','different','a','2026-03-09');
INSERT INTO "LiteLLM_SpendLogs" (request_id,call_type,"startTime","endTime",model,metadata,messages,response,proxy_server_request)
VALUES ('first','chat','2026-03-08 02:00:00.001',now(),'model',
 '{"guardrail_information":[{"guardrail_name":"tools","guardrail_status":"flagged"},
 {"guardrail_id":"","guardrail_name":"tools","guardrail_status":"blocked","confidence_score":0.873,"risk_score":1,"duration":0.0178,"guardrail_response":"first"},
 {"guardrail_id":"tools","guardrail_status":"blocked","guardrail_response":"last"}]}',
 '[{"content":"hi"},{"content":"again"}]','"reply"','{"messages":"ignored"}'),
 ('second','chat',now(),now(),'second',to_jsonb('{"guardrail_information":[{"guardrail_id":"fixed","guardrail_status":"not_run"}]}'::text),
 '{}','{}',to_jsonb('{"body":{"messages":"fallback"}}'::text));
"#;

#[tokio::test]
async fn postgres_log_pages() {
    let (fixture, pool, app) = database(INDEX).await;
    let path = "/guardrails/usage/logs?guardrail_id=fixed&page_size=1";
    let first = get(&app, path, StatusCode::OK).await;
    assert!(first.contains(r#""id":"first","timestamp":"2026-03-08T02:00:00.001000+00:00","action":"blocked","score":0.87,"latency_ms":18.0,"model":"model","input_snippet":"hi again","output_snippet":"reply","reason":"first"}],"total":3"#));
    let second = get(&app, &format!("{path}&page=2"), StatusCode::OK).await;
    assert!(second.contains(r#""action":"not_run""#));
    assert!(second.contains(r#""input_snippet":"fallback","output_snippet":null"#));
    let filtered = get(&app, &format!("{path}&action=not_run"), StatusCode::OK).await;
    assert_eq!(filtered, r#"{"logs":[],"total":3,"page":1,"page_size":1}"#);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_log_filters() {
    let (fixture, pool, app) = database(INDEX).await;
    let path = "/guardrails/usage/logs?guardrail_id=fixed";
    let policy = get(&app, "/guardrails/usage/logs?policy_id=a", StatusCode::OK).await;
    assert!(policy.contains(r#""total":3"#));
    let bounds = format!("{path}&policy_id=a&start_date=2026-03-08&end_date=2026-03-08");
    assert!(
        get(&app, &bounds, StatusCode::OK)
            .await
            .contains(r#""total":2"#)
    );
    let timed = "/guardrails/usage/logs?policy_id=a&start_date=2026-03-08T00:00:01Z&end_date=2026-03-09T01:00:00%2B02:00";
    assert!(
        get(&app, timed, StatusCode::OK)
            .await
            .contains(r#""total":0"#)
    );
    let unknown = "/guardrails/usage/logs?guardrail_id=different";
    let missing = get(&app, unknown, StatusCode::OK).await;
    assert_eq!(missing, r#"{"logs":[],"total":1,"page":1,"page_size":50}"#);
    let empty = get(&app, "/guardrails/usage/logs?start_date=x", StatusCode::OK).await;
    assert_eq!(empty, r#"{"logs":[],"total":0,"page":1,"page_size":50}"#);
    let failure = get(
        &app,
        &format!("{path}&start_date=x"),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(failure.contains(r#""type":"internal_server_error","param":null,"code":"500""#));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_log_bounds() {
    let (fixture, pool, app) = database(INDEX).await;
    let logs = "/guardrails/usage/logs?policy_id=a";
    let at_end = format!("{logs}&start_date=%202026-03-08T23:59:59Z%20&end_date=2026-03-08");
    let single = get(&app, &at_end, StatusCode::OK).await;
    assert!(single.contains(r#""total":1"#));
    assert!(single.contains(r#""id":"first""#));
    let before = format!("{logs}&end_date=2026-03-08T00:00:00");
    let earliest = get(&app, &before, StatusCode::OK).await;
    assert!(earliest.contains(r#""id":"second""#));
    assert!(earliest.contains(r#""total":1"#));
    let midnight = format!("{logs}&end_date=2026-03-08T");
    assert_eq!(get(&app, &midnight, StatusCode::OK).await, earliest);
    pool.close();
    fixture.close_async().await.unwrap();
}
