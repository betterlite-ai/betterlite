#![cfg(test)]

use std::fs::read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::deadline::TlsCanceller;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::{
    LiteLLMToolTableRow, ToolDetailResponse, ToolListResponse, ToolSpendResponse,
    ToolUsageLogsResponse,
};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, TimeZone as _, Utc};
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tower::ServiceExt as _;

use crate::tool_policy_routes::routes::routes;
use crate::tool_policy_routes::state::ToolPolicyState;
use crate::tool_reports::days::{log_bounds, parse_python_date, spend_window};
use crate::tool_reports::decode::{decode_stored_snippet, decode_tool_report};
use crate::tool_reports::error::ToolReportError;
use crate::tool_reports::handlers::{input_policy_filter, policy_options};
use crate::tool_reports::logs::{LogPagination, log_pagination, logs_response};
use crate::tool_reports::rows::{IndexRow, SpendLogRow, decimal_money};
use crate::tool_reports::snippet::input_snippet_for_tool_log;

const USER_INSERT_SQL: &str =
    r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_alias) VALUES ($1, $2, $3)"#;
const TOKEN_INSERT_SQL: &str =
    r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, key_alias) VALUES ($1, $2, $3)"#;
const TOOL_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ToolTable" (tool_id, tool_name, input_policy, output_policy, key_hash) VALUES ($1, $2, $3, 'untrusted', $4)"#;
const PERMISSION_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, blocked_tools) VALUES ($1, $2)"#;
const TEAM_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, object_permission_id) VALUES ($1, $2, $3)"#;
const DAILY_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_DailyToolSpend" (date, tool_name, spend, total_tokens, request_count, updated_at) VALUES ($1, $2, $3, $4, $5, CURRENT_TIMESTAMP)"#;
const INDEX_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_SpendLogToolIndex" (request_id, tool_name, start_time) VALUES ($1, $2, $3::text::timestamp(3))"#;
const SPEND_LOG_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, call_type, startTime, endTime, model, spend, total_tokens, messages, proxy_server_request) VALUES ($1, 'acompletion', $2::text::timestamp(3), $2::text::timestamp(3), $3, $4, $5, $6::text::jsonb, $7::text::jsonb)"#;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Harness {
    async fn start() -> Self {
        let url = Environment::parse_from(["tool-report-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .expect("the fixture pool builds");
        Self { fixture, pool }
    }

    fn store(&self) -> Arc<PostgresStore> {
        Arc::new(PostgresStore {
            pool: Some(self.pool.clone()),
        })
    }

    fn router(&self) -> Router {
        routes(state(Some(self.store()), Utc::now))
    }

    fn router_at(&self, now: fn() -> DateTime<Utc>) -> Router {
        routes(state(Some(self.store()), now))
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        self.pool
            .get()
            .await
            .expect("a fixture connection")
            .execute(sql, params)
            .await
            .expect("the statement runs");
    }

    async fn insert_tool(&self, tool_id: &str, tool_name: &str, policy: &str, key: Option<&str>) {
        self.execute(TOOL_INSERT_SQL, &[&tool_id, &tool_name, &policy, &key])
            .await;
    }

    async fn insert_daily(
        &self,
        date: &str,
        tool_name: &str,
        spend: f64,
        total_tokens: i64,
        request_count: i64,
    ) {
        self.execute(
            DAILY_INSERT_SQL,
            &[&date, &tool_name, &spend, &total_tokens, &request_count],
        )
        .await;
    }

    async fn insert_index(&self, request_id: &str, tool_name: &str, start_time: &str) {
        self.execute(INDEX_INSERT_SQL, &[&request_id, &tool_name, &start_time])
            .await;
    }

    async fn insert_log(
        &self,
        request_id: &str,
        start_time: &str,
        model: &str,
        spend: f64,
        total_tokens: i32,
        messages: Option<&str>,
        proxy_server_request: Option<&str>,
    ) {
        self.execute(
            SPEND_LOG_INSERT_SQL,
            &[
                &request_id,
                &start_time,
                &model,
                &spend,
                &total_tokens,
                &messages,
                &proxy_server_request,
            ],
        )
        .await;
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

fn state(store: Option<Arc<PostgresStore>>, now: fn() -> DateTime<Utc>) -> ToolPolicyState {
    ToolPolicyState {
        store,
        registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        canceller: Box::new(TlsCanceller { tls: NoTls }),
        deadline: Duration::from_secs(5),
        now,
    }
}

fn caller_with_roles(user_id: &str, roles: Vec<Role>) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("caller"),
            issuer: None,
            audience: Vec::new(),
            user: Some(UserIdentity {
                id: String::from(user_id),
                external_id: None,
                user_name: None,
                email: None,
                display_name: None,
            }),
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles,
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(None),
        },
    }
}

fn caller(user_id: &str) -> AuthContext {
    caller_with_roles(user_id, Vec::new())
}

fn admin() -> AuthContext {
    caller_with_roles("admin", vec![Role::PlatformAdmin])
}

fn viewer() -> AuthContext {
    caller_with_roles("viewer", vec![Role::PlatformViewer])
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap()
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
    allow: Option<String>,
}

impl Reply {
    fn detail(&self) -> String {
        serde_json::from_slice::<FlatDetail>(&self.body)
            .expect("a detail body")
            .detail
    }

    fn body_text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("the response body is UTF-8 text")
    }

    fn validation(&self) -> Vec<ValidationIssue> {
        serde_json::from_slice::<ValidationBody>(&self.body)
            .expect("a validation body")
            .detail
    }
}

#[derive(Deserialize)]
struct FlatDetail {
    detail: String,
}

#[derive(Deserialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

#[derive(Deserialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<String>,
    msg: String,
}

async fn send(router: Router, method: Method, uri: &str, caller: Option<&AuthContext>) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = router.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let allow = response
        .headers()
        .get(header::ALLOW)
        .map(|value| value.to_str().expect("an ASCII allow header").to_owned());
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        body: bytes.to_vec(),
        allow,
    }
}

#[derive(Deserialize)]
struct OptionsBody {
    input_policies: Vec<OptionEntry>,
    output_policies: Vec<OptionEntry>,
}

#[derive(Deserialize)]
struct OptionEntry {
    value: String,
    label: String,
    description: String,
}

#[test]
fn options_are_the_static_policy_lists() {
    let options = policy_options();
    let values: Vec<&str> = options
        .input_policies
        .iter()
        .map(|option| option.value.as_str())
        .collect();
    assert_eq!(values, vec!["untrusted", "trusted", "blocked"]);
    assert_eq!(options.input_policies[0].label, "Untrusted");
    assert!(
        options.input_policies[1]
            .description
            .contains("trusted input")
    );
    assert_eq!(options.output_policies.len(), 2);
    assert_eq!(options.output_policies[1].value, "trusted");
    assert!(
        options.output_policies[0]
            .description
            .contains("prompt injection")
    );
}

#[test]
fn input_policy_filter_reads_the_literal_values() {
    assert!(input_policy_filter(b"").unwrap().is_none());
    assert_eq!(
        input_policy_filter(b"input_policy=trusted&input_policy=blocked")
            .unwrap()
            .map(|policy| policy.as_str()),
        Some("blocked")
    );
    let issues = match input_policy_filter(b"input_policy=dual_llm") {
        Err(ToolReportError::Validation { issues }) => issues.0,
        Ok(_) => panic!("a rejected literal"),
        Err(other) => panic!("{other}"),
    };
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "literal_error");
    assert_eq!(issues[0].loc, ["query", "input_policy"]);
    assert_eq!(
        issues[0].msg,
        "Input should be 'trusted', 'untrusted' or 'blocked'"
    );
    drop(input_policy_filter(b"input_policy=").unwrap_err());
}

#[test]
fn log_pagination_applies_defaults_and_bounds() {
    assert_eq!(
        log_pagination(b"").unwrap(),
        LogPagination {
            page: 1,
            page_size: 50
        }
    );
    assert_eq!(
        log_pagination(b"page=%2B2&page_size=100").unwrap(),
        LogPagination {
            page: 2,
            page_size: 100
        }
    );
    let issues = pagination_issues(b"page=0&page_size=101");
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].kind, "greater_than_equal");
    assert_eq!(issues[0].loc, ["query", "page"]);
    assert_eq!(issues[1].kind, "less_than_equal");
    assert_eq!(issues[1].loc, ["query", "page_size"]);
    let issues = pagination_issues(b"page_size=0");
    assert_eq!(issues[0].kind, "greater_than_equal");
    assert_eq!(issues[0].msg, "Input should be greater than or equal to 1");
    let issues = pagination_issues(b"page=abc");
    assert_eq!(issues[0].kind, "int_parsing");
    assert_eq!(
        issues[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
    let issues = pagination_issues(b"page=9223372036854775808");
    assert_eq!(issues[0].kind, "int_parsing");
}

fn pagination_issues(raw: &[u8]) -> Vec<ValidationIssueWire> {
    match log_pagination(raw) {
        Err(ToolReportError::Validation { issues }) => issues
            .0
            .into_iter()
            .map(|issue| ValidationIssueWire {
                kind: issue.kind.to_owned(),
                loc: issue.loc.map(str::to_owned).to_vec(),
                msg: issue.msg,
            })
            .collect(),
        Ok(_) => panic!("a rejected pagination"),
        Err(other) => panic!("{other}"),
    }
}

struct ValidationIssueWire {
    kind: String,
    loc: Vec<String>,
    msg: String,
}

#[test]
fn spend_window_parses_the_end_before_the_start() {
    let window = spend_window(b"start_date=2026-01-02&end_date=2026-01-31", fixed_now()).unwrap();
    assert_eq!(window.start_date, "2026-01-02");
    assert_eq!(window.end_date, "2026-01-31");
    let window = spend_window(b"start_date=2026-1-2", fixed_now()).unwrap();
    assert_eq!(window.start_date, "2026-01-02");
    assert_eq!(window.end_date, "2026-06-15");
    let window = spend_window(b"start_date=&end_date=", fixed_now()).unwrap();
    assert_eq!(window.start_date, "2026-05-16");
    assert_eq!(window.end_date, "2026-06-15");
    let rejected = spend_window(b"start_date=bad&end_date=worse", fixed_now()).unwrap_err();
    assert_eq!(
        rejected.to_string(),
        "Invalid date format: worse. Expected: 'YYYY-MM-DD'"
    );
    let rejected = spend_window(b"start_date=%202026-13-01", fixed_now()).unwrap_err();
    assert_eq!(
        rejected.to_string(),
        "Invalid date format:  2026-13-01. Expected: 'YYYY-MM-DD'"
    );
    assert!(parse_python_date("2026-01-01").is_some());
    assert!(parse_python_date("0000-01-01").is_none());
    assert!(parse_python_date("2026-13-01").is_none());
    assert!(parse_python_date("2026-01-01T00:00:00").is_none());
    assert!(parse_python_date("2026-001-01").is_none());
}

#[test]
fn log_bounds_ignore_dates_that_do_not_parse() {
    assert_eq!(
        log_bounds(Some("bad"), Some("2026-01-31")),
        (
            None,
            Some(
                parse_python_date("2026-01-31")
                    .unwrap()
                    .and_hms_opt(23, 59, 59)
                    .unwrap()
            )
        )
    );
    assert_eq!(log_bounds(None, None), (None, None));
}

#[test]
fn snippet_prefers_messages_and_falls_back_to_the_request() {
    let messages = decode_stored_snippet(br#"[{"role":"user","content":"hi"},{"content":2}]"#);
    assert_eq!(
        input_snippet_for_tool_log(messages.as_ref(), None).as_deref(),
        Some("hi 2")
    );
    assert_eq!(
        input_snippet_for_tool_log(
            None,
            decode_stored_snippet(br#"{"messages":[{"content":"from request"}]}"#).as_ref()
        )
        .as_deref(),
        Some("from request")
    );
    assert_eq!(
        input_snippet_for_tool_log(
            None,
            decode_stored_snippet(
                br#"{"messages":null,"body":{"messages":[{"content":"from body"}]}}"#
            )
            .as_ref()
        )
        .as_deref(),
        Some("from body")
    );
    assert_eq!(
        input_snippet_for_tool_log(
            None,
            decode_stored_snippet(br#""{\"body\": {\"messages\": [{\"content\": \"nested\"}]}}""#)
                .as_ref()
        )
        .as_deref(),
        Some("nested")
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(br#""not json""#).as_ref())
            .as_deref(),
        Some("not json")
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(b"false").as_ref()),
        None
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(b"0").as_ref()),
        None
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(br#""""#).as_ref()),
        None
    );
    assert_eq!(
        input_snippet_for_tool_log(decode_stored_snippet(b"null").as_ref(), None),
        None
    );
    assert_eq!(
        input_snippet_for_tool_log(decode_stored_snippet(b"\"{}\"").as_ref(), None),
        None
    );
}

#[test]
fn snippet_truncates_by_unicode_characters_only_when_longer() {
    let exactly_200 = "é".repeat(200);
    let twenty_one = format!("\"{}\"", "é".repeat(201));
    let long = decode_stored_snippet(twenty_one.as_bytes());
    let snippet = input_snippet_for_tool_log(long.as_ref(), None).expect("a snippet");
    assert_eq!(snippet.chars().count(), 203);
    assert!(snippet.ends_with("..."));
    let short = format!("\"{exactly_200}\"");
    let exact = decode_stored_snippet(short.as_bytes());
    assert_eq!(
        input_snippet_for_tool_log(exact.as_ref(), None),
        Some(exactly_200)
    );
}

#[test]
fn logs_response_skips_missing_spend_logs_but_keeps_the_total() {
    let start = parse_python_date("2026-01-02")
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap();
    let index_rows = vec![
        IndexRow {
            request_id: String::from("r2"),
            start_time: start,
        },
        IndexRow {
            request_id: String::from("r1"),
            start_time: start,
        },
    ];
    let spend_logs = vec![SpendLogRow {
        request_id: String::from("r2"),
        start_time: start,
        model: String::new(),
        spend: decimal_money("2").unwrap(),
        total_tokens: 3,
        messages: decode_stored_snippet(br#"[{"content":"hi"}]"#),
        proxy_server_request: None,
    }];
    let response = logs_response(
        &index_rows,
        &spend_logs,
        3,
        LogPagination {
            page: 1,
            page_size: 2,
        },
    );
    assert_eq!(response.total, 3);
    assert_eq!(response.page, 1);
    assert_eq!(response.page_size, 2);
    assert_eq!(response.logs.len(), 1);
    assert_eq!(response.logs[0].id, "r2");
    assert_eq!(response.logs[0].model, None);
    assert_eq!(response.logs[0].total_tokens, Some(3));
    assert_eq!(response.logs[0].input_snippet.as_deref(), Some("hi"));
    assert_eq!(response.logs[0].timestamp, "2026-01-02T10:00:00");
}

#[test]
fn decimal_money_keeps_a_json_float_scale() {
    assert_eq!(decimal_money("2").unwrap().to_string(), "2.0");
    assert_eq!(decimal_money("0.3").unwrap().to_string(), "0.3");
    assert_eq!(
        decimal_money("1e+20").unwrap().to_string(),
        "100000000000000000000"
    );
    assert!(decimal_money("NaN").is_none());
    assert_eq!(decimal_money("-0").unwrap().to_string(), "0.0");
}

#[test]
fn decode_tool_report_reads_both_kinds_of_bytes() {
    let decoded = decode_tool_report(b"start_date=2026-01-01&numbers=1");
    assert_eq!(
        decoded
            .query
            .last_value
            .get("start_date")
            .map(String::as_str),
        Some("2026-01-01")
    );
    assert_eq!(
        decoded.query.pairs,
        vec![
            (String::from("start_date"), String::from("2026-01-01")),
            (String::from("numbers"), String::from("1")),
        ]
    );
    let quoted = decode_tool_report(br#"{"messages":[]}"#);
    assert!(quoted.snippet.is_some());
    let not_json = decode_tool_report(b"a=%ZZ&b");
    assert!(not_json.snippet.is_none());
}

#[tokio::test]
async fn options_answer_without_a_database() {
    let router = routes(state(None, Utc::now));
    let reply = send(
        router,
        Method::GET,
        "/v1/tool/policy/options",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: OptionsBody = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.input_policies.len(), 3);
    assert_eq!(body.output_policies.len(), 2);
    assert_eq!(body.input_policies[2].value, "blocked");
    assert_eq!(body.output_policies[0].label, "Untrusted");
}

#[tokio::test]
async fn list_filters_by_policy_and_attaches_the_owner() {
    let harness = Harness::start().await;
    let token = "sk-tool-owner-key";
    let hashed = hash_token(token);
    harness
        .execute(
            USER_INSERT_SQL,
            &[&"user-1", &Some("owner@example.com"), &Some("Owner")],
        )
        .await;
    harness
        .execute(
            TOKEN_INSERT_SQL,
            &[&hashed, &"user-1", &Some("owner alias")],
        )
        .await;
    harness
        .insert_tool("tool-1", "get_weather", "trusted", Some(&hashed))
        .await;
    harness
        .insert_tool("tool-2", "get_time", "blocked", None)
        .await;
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/list?input_policy=trusted",
        Some(&caller("user-1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolListResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 1);
    assert_eq!(body.tools.len(), 1);
    assert_eq!(body.tools[0].tool_name, "get_weather");
    let owner = body.tools[0].user.as_ref().expect("the owner");
    assert_eq!(owner.user_id, "user-1");
    assert_eq!(owner.user_email.as_deref(), Some("owner@example.com"));
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/list?input_policy=dual_llm",
        Some(&caller("user-1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.validation();
    assert_eq!(issues[0].kind, "literal_error");
    assert_eq!(issues[0].loc, ["query", "input_policy"]);
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/list",
        Some(&caller("user-1")),
    )
    .await;
    let body: ToolListResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 2);
    harness.close().await;
}

#[tokio::test]
async fn tool_reads_need_a_database() {
    let router = routes(state(None, Utc::now));
    for path in [
        "/v1/tool/list",
        "/v1/tool/get_weather",
        "/v1/tool/get_weather/detail",
        "/v1/tool/get_weather/logs",
    ] {
        let reply = send(router.clone(), Method::GET, path, Some(&caller("u1"))).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert_eq!(
            reply.detail(),
            CommonProxyErrors::DbNotConnectedError.as_str()
        );
    }
}

#[tokio::test]
async fn detail_serves_slashed_names_and_their_team_overrides() {
    let harness = Harness::start().await;
    harness
        .insert_tool("tool-1", "dir/sub tool", "blocked", None)
        .await;
    harness
        .execute(
            PERMISSION_INSERT_SQL,
            &[&"perm-1", &vec![String::from("dir/sub tool")]],
        )
        .await;
    harness
        .execute(
            TEAM_INSERT_SQL,
            &[&"team-a", &Some("Team A"), &Some("perm-1")],
        )
        .await;
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/dir/sub%20tool/detail",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolDetailResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.tool.tool_name, "dir/sub tool");
    assert_eq!(body.overrides.len(), 1);
    assert_eq!(body.overrides[0].team_id.as_deref(), Some("team-a"));
    assert_eq!(body.overrides[0].key_hash, None);
    assert_eq!(body.overrides[0].key_alias.as_deref(), Some("Team A"));
    assert_eq!(body.overrides[0].override_id, "perm-1");
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/dir/sub%20tool",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let tool: LiteLLMToolTableRow = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(tool.tool_name, "dir/sub tool");
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/missing",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail(), "Tool 'missing' not found");
    harness.close().await;
}

#[tokio::test]
async fn spend_checks_the_role_before_the_database() {
    let router = routes(state(None, Utc::now));
    let reply = send(router.clone(), Method::GET, "/v1/tool/spend", None).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail(),
        "Only proxy admin roles can view tool spend across the deployment"
    );
    let reply = send(
        router.clone(),
        Method::GET,
        "/v1/tool/spend",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = send(router, Method::GET, "/v1/tool/spend", Some(&admin())).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn spend_rejects_a_bad_date_after_the_database_check() {
    let harness = Harness::start().await;
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/spend?start_date=2026-13-01",
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail(),
        "Invalid date format: 2026-13-01. Expected: 'YYYY-MM-DD'"
    );
    let router = routes(state(None, Utc::now));
    let reply = send(
        router,
        Method::GET,
        "/v1/tool/spend?start_date=bad",
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    harness.close().await;
}

#[tokio::test]
async fn spend_aggregates_the_top_hundred_tools_and_only_their_days() {
    let harness = Harness::start().await;
    for index in 0..100 {
        let name = format!("a-{index:03}");
        harness
            .insert_daily("2026-01-01", &name, f64::from(index) + 1.0, 10, 1)
            .await;
    }
    harness
        .insert_daily("2026-01-02", "a-100", 50.5, 20, 2)
        .await;
    harness
        .insert_daily("2026-01-03", "a-100", 50.5, 30, 3)
        .await;
    harness
        .insert_daily("2025-12-31", "outside", 999.0, 1, 1)
        .await;
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/spend?start_date=2026-01-01&end_date=2026-01-31",
        Some(&admin()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    assert!(reply.body_text().contains("\"spend\":101.0"));
    let body: ToolSpendResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.start_date.as_deref(), Some("2026-01-01"));
    assert_eq!(body.end_date.as_deref(), Some("2026-01-31"));
    assert_eq!(body.by_tool.len(), 100);
    assert_eq!(body.by_tool[0].tool_name, "a-100");
    assert_eq!(body.by_tool[0].call_count, 5);
    assert_eq!(body.by_tool[0].total_tokens, 50);
    assert_eq!(body.by_tool[0].spend.to_string(), "101.0");
    assert!(body.by_tool.iter().all(|row| row.tool_name != "a-000"));
    assert!(body.by_tool.iter().all(|row| row.tool_name != "outside"));
    assert_eq!(body.daily.len(), 101);
    assert_eq!(body.daily[0].tool_name, "a-100");
    assert_eq!(body.daily[0].date, "2026-01-02");
    assert!(body.daily.iter().all(|row| row.tool_name != "a-000"));
    harness.close().await;
}

#[tokio::test]
async fn spend_defaults_to_the_thirty_days_before_now() {
    let harness = Harness::start().await;
    harness
        .insert_daily("2026-05-16", "inside", 1.5, 1, 1)
        .await;
    harness.insert_daily("2026-06-15", "edge", 2.5, 1, 1).await;
    harness
        .insert_daily("2026-05-15", "outside", 3.5, 1, 1)
        .await;
    let reply = send(
        harness.router_at(fixed_now),
        Method::GET,
        "/v1/tool/spend?start_date=&end_date=",
        Some(&viewer()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolSpendResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.start_date.as_deref(), Some("2026-05-16"));
    assert_eq!(body.end_date.as_deref(), Some("2026-06-15"));
    let names: Vec<&str> = body
        .by_tool
        .iter()
        .map(|row| row.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["edge", "inside"]);
    harness.close().await;
}

#[tokio::test]
async fn logs_count_dangling_index_rows_and_render_the_latest_page() {
    let harness = Harness::start().await;
    harness
        .insert_index("r-old", "get_weather", "2026-01-01T10:00:00")
        .await;
    harness
        .insert_index("r-new", "get_weather", "2026-01-02T10:00:00")
        .await;
    harness
        .insert_index("r-dangling", "get_weather", "2026-01-03T10:00:00")
        .await;
    harness
        .insert_log(
            "r-old",
            "2026-01-01T10:00:00",
            "gpt-4",
            0.125,
            7,
            Some(r#"[{"role":"user","content":"old"}]"#),
            None,
        )
        .await;
    harness
        .insert_log(
            "r-new",
            "2026-01-02T10:00:00",
            "",
            2.0,
            3,
            None,
            Some(r#"{"messages":[{"content":"new"}]}"#),
        )
        .await;
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/get_weather/logs?page=1&page_size=2",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolUsageLogsResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 3);
    assert_eq!(body.page, 1);
    assert_eq!(body.page_size, 2);
    assert_eq!(body.logs.len(), 1);
    assert_eq!(body.logs[0].id, "r-new");
    assert_eq!(body.logs[0].model, None);
    assert_eq!(body.logs[0].spend.unwrap().to_string(), "2.0");
    assert_eq!(body.logs[0].total_tokens, Some(3));
    assert_eq!(body.logs[0].input_snippet.as_deref(), Some("new"));
    assert_eq!(body.logs[0].timestamp, "2026-01-02T10:00:00");
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/get_weather/logs?page=2&page_size=2",
        Some(&caller("u1")),
    )
    .await;
    let body: ToolUsageLogsResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 3);
    assert_eq!(body.logs.len(), 1);
    assert_eq!(body.logs[0].id, "r-old");
    assert_eq!(body.logs[0].model.as_deref(), Some("gpt-4"));
    assert_eq!(body.logs[0].spend.unwrap().to_string(), "0.125");
    assert_eq!(body.logs[0].input_snippet.as_deref(), Some("old"));
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/get_weather/logs?start_date=2026-01-02&end_date=2026-01-02",
        Some(&caller("u1")),
    )
    .await;
    let body: ToolUsageLogsResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 1);
    assert_eq!(body.logs.len(), 1);
    assert_eq!(body.logs[0].id, "r-new");
    let reply = send(
        harness.router(),
        Method::GET,
        "/v1/tool/get_weather/logs?start_date=2026-13-01",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: ToolUsageLogsResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 3);
    harness.close().await;
}

#[tokio::test]
async fn logs_reject_bad_pagination_before_the_database() {
    let router = routes(state(None, Utc::now));
    let reply = send(
        router,
        Method::GET,
        "/v1/tool/get_weather/logs?page=0&page_size=101",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.validation();
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].kind, "greater_than_equal");
    assert_eq!(issues[0].loc, ["query", "page"]);
    assert_eq!(issues[1].kind, "less_than_equal");
    assert_eq!(issues[1].loc, ["query", "page_size"]);
    assert_eq!(issues[1].msg, "Input should be less than or equal to 100");
}

#[tokio::test]
async fn unknown_methods_answer_405_with_the_get_allow_header() {
    let router = routes(state(None, Utc::now));
    let reply = send(router.clone(), Method::POST, "/v1/tool/list", None).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some("GET"));
    assert_eq!(reply.detail(), "Method Not Allowed");
    let reply = send(router, Method::PUT, "/v1/tool/get_weather", None).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some("GET"));
}

#[rstest]
fn replays_the_tool_report_corpus(#[files("fuzz/corpus/tool_report/*")] path: PathBuf) {
    let bytes = read(path).expect("a corpus file");
    drop(decode_tool_report(&bytes));
}
