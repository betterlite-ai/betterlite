use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_db::database_replica::stores::RoutedStores;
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
use rust_decimal::{Decimal, prelude::ToPrimitive as _};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tower::ServiceExt as _;

use crate::tool_policy_routes::routes::routes;
use crate::tool_policy_routes::state::ToolPolicyState;

const USER_INSERT_SQL: &str =
    r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_alias) VALUES ($1, $2, $3)"#;
const TOKEN_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, key_alias, models) VALUES ($1, $2, $3, '{}')"#;
const TOOL_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ToolTable" (tool_id, tool_name, input_policy, output_policy, key_hash) VALUES ($1, $2, $3, 'untrusted', $4)"#;
const DATED_TOOL_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ToolTable" (tool_id, tool_name, input_policy, output_policy, last_used_at, created_at, updated_at) VALUES ($1, $2, 'untrusted', 'untrusted', $3::text::timestamp(3), $4::text::timestamp(3), $5::text::timestamp(3))"#;
const PERMISSION_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, blocked_tools) VALUES ($1, $2)"#;
const TEAM_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, object_permission_id) VALUES ($1, $2, $3)"#;
const DAILY_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_DailyToolSpend" (date, tool_name, spend, total_tokens, request_count, updated_at) VALUES ($1, $2, $3, $4, $5, CURRENT_TIMESTAMP)"#;
const HUNDRED_DAILY_ROWS_SQL: &str = r#"INSERT INTO "LiteLLM_DailyToolSpend" (date, tool_name, spend, total_tokens, request_count, updated_at) SELECT '2026-01-01', 'a-' || lpad(series::text, 3, '0'), series + 1, 10, 1, CURRENT_TIMESTAMP FROM generate_series(0, 99) AS generated(series)"#;
const INDEX_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_SpendLogToolIndex" (request_id, tool_name, start_time) VALUES ($1, $2, $3::text::timestamp(3))"#;
const SPEND_LOG_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, call_type, "startTime", "endTime", model, spend, total_tokens, messages, proxy_server_request) VALUES ($1, 'acompletion', $2::text::timestamp(3), $2::text::timestamp(3), $3, $4, $5, $6::text::jsonb, $7::text::jsonb)"#;
const SPEND_JANUARY: &str = "/v1/tool/spend?start_date=2026-01-01&end_date=2026-01-31";
const SPEND_ONE_DAY: &str = "/v1/tool/spend?start_date=2026-01-01&end_date=2026-01-01";
const SPEND_DEFAULT_WINDOW: &str = "/v1/tool/spend?start_date=&end_date=";
const LOGS_FIRST_PAGE: &str = "/v1/tool/get_weather/logs?page=1&page_size=2";
const LOGS_SECOND_PAGE: &str = "/v1/tool/get_weather/logs?page=2&page_size=2";
const LOGS_THIRD_ROW: &str = "/v1/tool/get_weather/logs?page=3&page_size=1";
const LOGS_ONE_DAY: &str = "/v1/tool/get_weather/logs?start_date=2026-01-02&end_date=2026-01-02";
const LOGS_BAD_DAY: &str = "/v1/tool/get_weather/logs?start_date=2026-13-01";

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Clone, Copy)]
struct DailySpendSeed<'text> {
    date: &'text str,
    tool_name: &'text str,
    spend: Decimal,
    total_tokens: i64,
    request_count: i64,
}

#[derive(Clone, Copy)]
struct SpendLogSeed<'text> {
    request_id: &'text str,
    start_time: &'text str,
    model: &'text str,
    spend: Decimal,
    total_tokens: i32,
    messages: Option<&'text str>,
    proxy_server_request: Option<&'text str>,
}

// The seeds carry money as Decimal; only the insert turns it into the table's stored double.
const fn decimal(mantissa: u32, scale: u32) -> Decimal {
    Decimal::from_parts(mantissa, 0, 0, false, scale)
}

const TOP_HUNDRED_SEEDS: [DailySpendSeed<'static>; 3] = [
    DailySpendSeed {
        date: "2026-01-02",
        tool_name: "a-100",
        spend: decimal(505, 1),
        total_tokens: 20,
        request_count: 2,
    },
    DailySpendSeed {
        date: "2026-01-03",
        tool_name: "a-100",
        spend: decimal(505, 1),
        total_tokens: 30,
        request_count: 3,
    },
    DailySpendSeed {
        date: "2025-12-31",
        tool_name: "outside",
        spend: decimal(9990, 1),
        total_tokens: 1,
        request_count: 1,
    },
];

const SPEND_TIE_SEEDS: [DailySpendSeed<'static>; 2] = [
    DailySpendSeed {
        date: "2026-01-01",
        tool_name: "tie-b",
        spend: decimal(20, 1),
        total_tokens: 10,
        request_count: 1,
    },
    DailySpendSeed {
        date: "2026-01-01",
        tool_name: "tie-a",
        spend: decimal(20, 1),
        total_tokens: 10,
        request_count: 1,
    },
];

const DEFAULT_WINDOW_SEEDS: [DailySpendSeed<'static>; 3] = [
    DailySpendSeed {
        date: "2026-05-16",
        tool_name: "inside",
        spend: decimal(15, 1),
        total_tokens: 1,
        request_count: 1,
    },
    DailySpendSeed {
        date: "2026-06-15",
        tool_name: "edge",
        spend: decimal(25, 1),
        total_tokens: 1,
        request_count: 1,
    },
    DailySpendSeed {
        date: "2026-05-15",
        tool_name: "outside",
        spend: decimal(35, 1),
        total_tokens: 1,
        request_count: 1,
    },
];

const PAGE_INDEX_ROWS: [(&str, &str, &str); 3] = [
    ("r-old", "get_weather", "2026-01-01T10:00:00"),
    ("r-new", "get_weather", "2026-01-02T10:00:00"),
    ("r-dangling", "get_weather", "2026-01-03T10:00:00"),
];

const PAGE_SPEND_LOGS: [SpendLogSeed<'static>; 2] = [
    SpendLogSeed {
        request_id: "r-old",
        start_time: "2026-01-01T10:00:00",
        model: "gpt-4",
        spend: decimal(125, 3),
        total_tokens: 7,
        messages: Some(r#"[{"role":"user","content":"old"}]"#),
        proxy_server_request: None,
    },
    SpendLogSeed {
        request_id: "r-new",
        start_time: "2026-01-02T10:00:00",
        model: "",
        spend: decimal(20, 1),
        total_tokens: 3,
        messages: None,
        proxy_server_request: Some(r#"{"messages":[{"content":"new"}]}"#),
    },
];

const TIE_INDEX_ROWS: [(&str, &str, &str); 2] = [
    ("r-a", "get_weather", "2026-01-01T10:00:00"),
    ("r-b", "get_weather", "2026-01-01T10:00:00"),
];

const TIE_SPEND_LOGS: [SpendLogSeed<'static>; 2] = [
    SpendLogSeed {
        request_id: "r-a",
        start_time: "2026-01-01T10:00:00",
        model: "",
        spend: decimal(5, 1),
        total_tokens: 1,
        messages: None,
        proxy_server_request: None,
    },
    SpendLogSeed {
        request_id: "r-b",
        start_time: "2026-01-01T10:00:00",
        model: "",
        spend: decimal(5, 1),
        total_tokens: 1,
        messages: None,
        proxy_server_request: None,
    },
];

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

    async fn insert_daily(&self, seed: DailySpendSeed<'_>) {
        let stored_spend = seed
            .spend
            .to_f64()
            .expect("the seeded spend is a stored double");
        self.execute(
            DAILY_INSERT_SQL,
            &[
                &seed.date,
                &seed.tool_name,
                &stored_spend,
                &seed.total_tokens,
                &seed.request_count,
            ],
        )
        .await;
    }

    async fn insert_daily_rows(&self, seeds: &[DailySpendSeed<'_>]) {
        for seed in seeds {
            self.insert_daily(*seed).await;
        }
    }

    async fn insert_index(&self, request_id: &str, tool_name: &str, start_time: &str) {
        self.execute(INDEX_INSERT_SQL, &[&request_id, &tool_name, &start_time])
            .await;
    }

    async fn insert_index_rows(&self, rows: &[(&str, &str, &str)]) {
        for (request_id, tool_name, start_time) in rows {
            self.insert_index(request_id, tool_name, start_time).await;
        }
    }

    async fn insert_spend_logs(&self, seeds: &[SpendLogSeed<'_>]) {
        for seed in seeds {
            let stored_spend = seed
                .spend
                .to_f64()
                .expect("the seeded spend is a stored double");
            self.execute(
                SPEND_LOG_INSERT_SQL,
                &[
                    &seed.request_id,
                    &seed.start_time,
                    &seed.model,
                    &stored_spend,
                    &seed.total_tokens,
                    &seed.messages,
                    &seed.proxy_server_request,
                ],
            )
            .await;
        }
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
        store: store.map(RoutedStores::writer_only),
        reconnect: None,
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

async fn get(harness: &Harness, uri: &str) -> Reply {
    send(harness.router(), Method::GET, uri, Some(&caller("user-1"))).await
}

async fn logs_page(harness: &Harness, uri: &str) -> ToolUsageLogsResponse {
    let reply = get(harness, uri).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    serde_json::from_slice(&reply.body).unwrap()
}

async fn spend_page(harness: &Harness, uri: &str) -> Reply {
    send(harness.router(), Method::GET, uri, Some(&admin())).await
}

async fn seed_owner(harness: &Harness, hashed: &str) {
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
}

async fn seed_team_override(harness: &Harness, permission_id: &str, tool_name: &str) {
    harness
        .execute(
            PERMISSION_INSERT_SQL,
            &[&permission_id, &vec![String::from(tool_name)]],
        )
        .await;
    harness
        .execute(
            TEAM_INSERT_SQL,
            &[&"team-a", &Some("Team A"), &Some(permission_id)],
        )
        .await;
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
    assert!(!body.input_policies[0].description.is_empty());
}

#[tokio::test]
async fn list_filters_by_policy_and_attaches_the_owner() {
    let harness = Harness::start().await;
    let hashed = hash_token("sk-tool-owner-key");
    seed_owner(&harness, &hashed).await;
    harness
        .insert_tool("tool-1", "get_weather", "trusted", Some(hashed.as_str()))
        .await;
    harness
        .insert_tool("tool-2", "get_time", "blocked", None)
        .await;
    let reply = get(&harness, "/v1/tool/list?input_policy=trusted").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolListResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.total, 1);
    assert_eq!(body.tools.len(), 1);
    assert_eq!(body.tools[0].tool_name, "get_weather");
    let owner = body.tools[0].user.as_ref().expect("the owner");
    assert_eq!(owner.user_id, "user-1");
    assert_eq!(owner.user_email.as_deref(), Some("owner@example.com"));
    let rejected = get(&harness, "/v1/tool/list?input_policy=dual_llm").await;
    assert_eq!(rejected.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = rejected.validation();
    assert_eq!(issues[0].kind, "literal_error");
    assert_eq!(issues[0].loc, ["query", "input_policy"]);
    let all = get(&harness, "/v1/tool/list").await;
    let all_body: ToolListResponse = serde_json::from_slice(&all.body).unwrap();
    assert_eq!(all_body.total, 2);
    harness.close().await;
}

#[rstest]
#[case::list("/v1/tool/list")]
#[case::by_name("/v1/tool/get_weather")]
#[case::detail("/v1/tool/get_weather/detail")]
#[case::logs("/v1/tool/get_weather/logs")]
#[tokio::test]
async fn tool_reads_need_a_database(#[case] path: &str) {
    let reply = send(
        routes(state(None, Utc::now)),
        Method::GET,
        path,
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
    assert_eq!(
        reply.detail(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn detail_serves_slashed_names_and_their_team_overrides() {
    let harness = Harness::start().await;
    harness
        .insert_tool("tool-1", "dir/sub tool", "blocked", None)
        .await;
    seed_team_override(&harness, "perm-1", "dir/sub tool").await;
    let reply = get(&harness, "/v1/tool/dir/sub%20tool/detail").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolDetailResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.tool.tool_name, "dir/sub tool");
    assert_eq!(body.overrides.len(), 1);
    assert_eq!(body.overrides[0].team_id.as_deref(), Some("team-a"));
    assert_eq!(body.overrides[0].key_hash, None);
    assert_eq!(body.overrides[0].key_alias.as_deref(), Some("Team A"));
    assert_eq!(body.overrides[0].override_id, "perm-1");
    let named = get(&harness, "/v1/tool/dir/sub%20tool").await;
    assert_eq!(named.status, StatusCode::OK);
    let tool: LiteLLMToolTableRow = serde_json::from_slice(&named.body).unwrap();
    assert_eq!(tool.tool_name, "dir/sub tool");
    let missing = get(&harness, "/v1/tool/missing").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.detail(), "Tool 'missing' not found");
    harness.close().await;
}

#[derive(Deserialize)]
struct ToolTextRow {
    tool_name: String,
    created_at: Option<String>,
    updated_at: Option<String>,
    last_used_at: Option<String>,
}

#[derive(Deserialize)]
struct ToolListText {
    tools: Vec<ToolTextRow>,
}

#[derive(Deserialize)]
struct ToolDetailText {
    tool: ToolTextRow,
}

// The row is stored as naive TIMESTAMP(3) text; Prisma hands LiteLLM those wall times tagged UTC.
async fn seed_dated_tool(harness: &Harness) {
    let tool_id = String::from("tool-1");
    let tool_name = String::from("dated_tool");
    let last_used = String::from("2026-01-03T00:00:00");
    let created = String::from("2026-01-01T00:00:00");
    let updated = String::from("2026-01-02T03:04:05.123");
    harness
        .execute(
            DATED_TOOL_INSERT_SQL,
            &[&tool_id, &tool_name, &last_used, &created, &updated],
        )
        .await;
}

// FastAPI's response_model writes a Prisma datetime the way pydantic writes JSON: UTC as Z, with six fraction digits when microseconds are present.
#[tokio::test]
async fn tool_datetimes_read_as_pydantic_json() {
    let harness = Harness::start().await;
    seed_dated_tool(&harness).await;
    let listed = get(&harness, "/v1/tool/list").await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body_text());
    let list: ToolListText = serde_json::from_slice(&listed.body).unwrap();
    assert_eq!(list.tools.len(), 1);
    let row = &list.tools[0];
    assert_eq!(row.tool_name, "dated_tool");
    assert_eq!(row.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(
        row.updated_at.as_deref(),
        Some("2026-01-02T03:04:05.123000Z")
    );
    assert_eq!(row.last_used_at.as_deref(), Some("2026-01-03T00:00:00Z"));
    let detailed = get(&harness, "/v1/tool/dated_tool/detail").await;
    assert_eq!(detailed.status, StatusCode::OK, "{}", detailed.body_text());
    let detail: ToolDetailText = serde_json::from_slice(&detailed.body).unwrap();
    let detail_row = &detail.tool;
    assert_eq!(
        detail_row.created_at.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(
        detail_row.updated_at.as_deref(),
        Some("2026-01-02T03:04:05.123000Z")
    );
    harness.close().await;
}

#[tokio::test]
async fn bare_tool_read_writes_pydantic_json_datetimes() {
    let harness = Harness::start().await;
    seed_dated_tool(&harness).await;
    let named = get(&harness, "/v1/tool/dated_tool").await;
    assert_eq!(named.status, StatusCode::OK, "{}", named.body_text());
    let tool: ToolTextRow = serde_json::from_slice(&named.body).unwrap();
    assert_eq!(tool.tool_name, "dated_tool");
    assert_eq!(tool.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(
        tool.updated_at.as_deref(),
        Some("2026-01-02T03:04:05.123000Z")
    );
    assert_eq!(tool.last_used_at.as_deref(), Some("2026-01-03T00:00:00Z"));
    harness.close().await;
}

#[tokio::test]
async fn spend_checks_the_role_before_the_database() {
    let router = routes(state(None, Utc::now));
    let anonymous = send(router.clone(), Method::GET, "/v1/tool/spend", None).await;
    assert_eq!(anonymous.status, StatusCode::FORBIDDEN);
    assert_eq!(
        anonymous.detail(),
        "Only proxy admin roles can view tool spend across the deployment"
    );
    let user_reply = send(
        router.clone(),
        Method::GET,
        "/v1/tool/spend",
        Some(&caller("u1")),
    )
    .await;
    assert_eq!(user_reply.status, StatusCode::FORBIDDEN);
    let admin_reply = send(router, Method::GET, "/v1/tool/spend", Some(&admin())).await;
    assert_eq!(admin_reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        admin_reply.detail(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn spend_rejects_a_bad_date_after_the_database_check() {
    let harness = Harness::start().await;
    let bad_date = send(
        harness.router(),
        Method::GET,
        "/v1/tool/spend?start_date=2026-13-01",
        Some(&admin()),
    )
    .await;
    assert_eq!(bad_date.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        bad_date.detail(),
        "Invalid date format: 2026-13-01. Expected: 'YYYY-MM-DD'"
    );
    let router = routes(state(None, Utc::now));
    let missing_db = send(
        router,
        Method::GET,
        "/v1/tool/spend?start_date=bad",
        Some(&admin()),
    )
    .await;
    assert_eq!(missing_db.status, StatusCode::INTERNAL_SERVER_ERROR);
    harness.close().await;
}

#[tokio::test]
async fn spend_aggregates_the_top_hundred_tools_and_only_their_days() {
    let harness = Harness::start().await;
    harness.execute(HUNDRED_DAILY_ROWS_SQL, &[]).await;
    harness.insert_daily_rows(&TOP_HUNDRED_SEEDS).await;
    let reply = spend_page(&harness, SPEND_JANUARY).await;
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
    assert_eq!(body.daily[0].tool_name, "a-099");
    assert_eq!(body.daily[0].date, "2026-01-01");
    assert!(body.daily.iter().any(|row| row.tool_name == "a-100"));
    assert!(body.daily.iter().all(|row| row.tool_name != "a-000"));
    harness.close().await;
}

// Equal spend totals fall back to the tool name in both lists, which LiteLLM leaves to the database.
#[tokio::test]
async fn spend_orders_equal_totals_by_tool_name() {
    let harness = Harness::start().await;
    harness.insert_daily_rows(&SPEND_TIE_SEEDS).await;
    let reply = spend_page(&harness, SPEND_ONE_DAY).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body_text());
    let body: ToolSpendResponse = serde_json::from_slice(&reply.body).unwrap();
    let names: Vec<&str> = body
        .by_tool
        .iter()
        .map(|row| row.tool_name.as_str())
        .collect();
    assert_eq!(names, vec!["tie-a", "tie-b"]);
    let days: Vec<&str> = body
        .daily
        .iter()
        .map(|row| row.tool_name.as_str())
        .collect();
    assert_eq!(days, vec!["tie-a", "tie-b"]);
    harness.close().await;
}

#[tokio::test]
async fn spend_defaults_to_the_thirty_days_before_now() {
    let harness = Harness::start().await;
    harness.insert_daily_rows(&DEFAULT_WINDOW_SEEDS).await;
    let reply = send(
        harness.router_at(fixed_now),
        Method::GET,
        SPEND_DEFAULT_WINDOW,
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
    harness.insert_index_rows(&PAGE_INDEX_ROWS).await;
    harness.insert_spend_logs(&PAGE_SPEND_LOGS).await;
    let first = logs_page(&harness, LOGS_FIRST_PAGE).await;
    assert_eq!(first.total, 3);
    assert_eq!(first.page, 1);
    assert_eq!(first.page_size, 2);
    assert_eq!(first.logs.len(), 1);
    assert_eq!(first.logs[0].id, "r-new");
    assert_eq!(first.logs[0].model, None);
    assert_eq!(first.logs[0].spend.unwrap().to_string(), "2.0");
    assert_eq!(first.logs[0].total_tokens, Some(3));
    assert_eq!(first.logs[0].input_snippet.as_deref(), Some("new"));
    assert_eq!(first.logs[0].timestamp, "2026-01-02T10:00:00+00:00");
    let second = logs_page(&harness, LOGS_SECOND_PAGE).await;
    assert_eq!(second.total, 3);
    assert_eq!(second.logs.len(), 1);
    assert_eq!(second.logs[0].id, "r-old");
    assert_eq!(second.logs[0].model.as_deref(), Some("gpt-4"));
    assert_eq!(second.logs[0].spend.unwrap().to_string(), "0.125");
    assert_eq!(second.logs[0].input_snippet.as_deref(), Some("old"));
    harness.close().await;
}

#[tokio::test]
async fn logs_page_three_skips_to_the_last_row_and_ignores_a_bad_date() {
    let harness = Harness::start().await;
    harness.insert_index_rows(&PAGE_INDEX_ROWS).await;
    harness.insert_spend_logs(&PAGE_SPEND_LOGS).await;
    let third = logs_page(&harness, LOGS_THIRD_ROW).await;
    assert_eq!(third.total, 3);
    assert_eq!(third.logs.len(), 1);
    assert_eq!(third.logs[0].id, "r-old");
    let filtered = logs_page(&harness, LOGS_ONE_DAY).await;
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.logs.len(), 1);
    assert_eq!(filtered.logs[0].id, "r-new");
    let invalid = logs_page(&harness, LOGS_BAD_DAY).await;
    assert_eq!(invalid.total, 3);
    harness.close().await;
}

// Equal start times fall back to request_id descending, so a page of logs is deterministic.
#[tokio::test]
async fn log_pages_order_equal_start_times_by_request_id() {
    let harness = Harness::start().await;
    harness.insert_index_rows(&TIE_INDEX_ROWS).await;
    harness.insert_spend_logs(&TIE_SPEND_LOGS).await;
    let body = logs_page(&harness, LOGS_FIRST_PAGE).await;
    let ids: Vec<&str> = body.logs.iter().map(|log| log.id.as_str()).collect();
    assert_eq!(ids, vec!["r-b", "r-a"]);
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
    let post_reply = send(router.clone(), Method::POST, "/v1/tool/list", None).await;
    assert_eq!(post_reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post_reply.allow.as_deref(), Some("GET"));
    assert_eq!(post_reply.detail(), "Method Not Allowed");
    let put_reply = send(router, Method::PUT, "/v1/tool/get_weather", None).await;
    assert_eq!(put_reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(put_reply.allow.as_deref(), Some("GET"));
}

// The suffix wildcard needs a segment after /v1/tool/, so the two spellings Starlette redirects reach no route.
#[tokio::test]
async fn bare_tool_paths_match_no_route() {
    let router = routes(state(None, Utc::now));
    let slashless = send(router.clone(), Method::GET, "/v1/tool", None).await;
    assert_eq!(slashless.status, StatusCode::NOT_FOUND);
    let prefix = send(router, Method::GET, "/v1/tool/", None).await;
    assert_eq!(prefix.status, StatusCode::NOT_FOUND);
}
