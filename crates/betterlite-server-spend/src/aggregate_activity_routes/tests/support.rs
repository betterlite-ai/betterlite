use std::collections::BTreeMap;
use std::io;
use std::mem;
use std::str;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use betterlite_analytics::canonical_date::PublicError;
use betterlite_analytics::daily_metrics::{
    BreakdownMetrics, DailySpendData, DailySpendMetadata, DailySpendPage, KeyMetadata,
    KeyMetricWithMetadata, SpendMetrics,
};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::DailyActivityScope;
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::AuthContext;
use chrono::NaiveDate;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use tracing_subscriber::fmt::MakeWriter;

use crate::aggregate_activity_routes::routes;
use crate::aggregate_activity_routes::state::{ActivityReports, AggregateActivityState};
use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_entities::testing::user_lookup;
use crate::daily_activity_scopes::resolvers::Entity;

pub(super) const RANGE: &str = "start_date=2026-09-01&end_date=2026-09-02";
pub(super) const LONG_RANGE: &str = "start_date=2026-01-01&end_date=2027-02-06";
pub(super) const REVERSED_RANGE: &str = "start_date=2026-10-01&end_date=2026-09-01";
pub(super) const BROKEN_DATES: &str = "start_date=2026-9-1&end_date=2026-09-02";
pub(super) const TEAM_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, members_with_roles) VALUES
    ('team-a', 'Alpha', '[]'::jsonb),
    ('team-b', NULL, '[]'::jsonb);
"#;
pub(super) const SEARCH_SEED: &str = r#"
INSERT INTO "LiteLLM_DailyUserSpend" (id, user_id, date, api_key, model, spend, prompt_tokens, completion_tokens, cache_read_input_tokens, api_requests, successful_requests, failed_requests, updated_at) VALUES
    ('row-search', 'user-1', '2026-09-01', 'sk-a', NULL, '1.0'::text::float8, 10, 5, 0, 1, 1, 0, NOW());
"#;

fn principal(source_key: SourceKey) -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: "virtual-key".to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: None,
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: Vec::new(),
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key,
    }
}

// user_api_key_dict's fields the resolvers read, as the auth layer hands them over
pub(super) fn caller(user_id: Option<&str>, user_role: Option<&str>) -> AuthContext {
    let mut fields = BTreeMap::new();
    for (name, value) in [("user_id", user_id), ("user_role", user_role)] {
        if let Some(text) = value {
            fields.insert(String::from(name), JsonData::String(text.to_owned()));
        }
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    AuthContext {
        principal: principal(SourceKey(Some(key))),
    }
}

// the middleware authenticated the request but left no resolved key behind
pub(super) fn keyless_caller() -> AuthContext {
    AuthContext {
        principal: principal(SourceKey::default()),
    }
}

pub(super) struct AggregatedCall {
    pub(super) scope: DailyActivityScope,
    pub(super) entity_metadata: Option<EntityMetadata>,
    pub(super) include_entity_breakdown: bool,
    pub(super) api_key_limit: i64,
}

pub(super) struct SearchCall {
    pub(super) scope: DailyActivityScope,
    pub(super) search: String,
    pub(super) limit: i64,
}

// the two reads B3093 and the repository would answer, recorded so a test can inspect what the route asked for
#[derive(Default)]
pub(super) struct FakeReports {
    page: Mutex<Option<DailySpendPage>>,
    keys: Mutex<Vec<String>>,
    aggregate_error: Mutex<Option<PublicError>>,
    search_error: Mutex<Option<DailyActivityRepositoryError>>,
    aggregated_calls: Mutex<Vec<AggregatedCall>>,
    search_calls: Mutex<Vec<SearchCall>>,
}

impl FakeReports {
    pub(super) fn set_page(&self, page: DailySpendPage) {
        *self.page.lock().unwrap() = Some(page);
    }

    pub(super) fn set_keys(&self, keys: &[&str]) {
        *self.keys.lock().unwrap() = keys.iter().map(|key| (*key).to_owned()).collect();
    }

    pub(super) fn fail_aggregate(&self, error: PublicError) {
        *self.aggregate_error.lock().unwrap() = Some(error);
    }

    pub(super) fn fail_search(&self, error: DailyActivityRepositoryError) {
        *self.search_error.lock().unwrap() = Some(error);
    }

    pub(super) fn aggregated_calls(&self) -> Vec<AggregatedCall> {
        mem::take(&mut *self.aggregated_calls.lock().unwrap())
    }

    pub(super) fn search_calls(&self) -> Vec<SearchCall> {
        mem::take(&mut *self.search_calls.lock().unwrap())
    }
}

#[async_trait]
impl ActivityReports for FakeReports {
    async fn aggregated(
        &self,
        scope: &DailyActivityScope,
        entity_metadata: Option<&EntityMetadata>,
        include_entity_breakdown: bool,
        api_key_limit: i64,
    ) -> Result<DailySpendPage, PublicError> {
        self.aggregated_calls.lock().unwrap().push(AggregatedCall {
            scope: scope.clone(),
            entity_metadata: entity_metadata.cloned(),
            include_entity_breakdown,
            api_key_limit,
        });
        let aggregate_error = self.aggregate_error.lock().unwrap().clone();
        if let Some(error) = aggregate_error {
            return Err(error);
        }
        Ok(self.page.lock().unwrap().clone().unwrap_or_else(empty_page))
    }

    async fn search_keys(
        &self,
        scope: &DailyActivityScope,
        search: &str,
        limit: i64,
    ) -> Result<Vec<String>, DailyActivityRepositoryError> {
        self.search_calls.lock().unwrap().push(SearchCall {
            scope: scope.clone(),
            search: search.to_owned(),
            limit,
        });
        let search_error = self.search_error.lock().unwrap().take();
        if let Some(error) = search_error {
            return Err(error);
        }
        Ok(self.keys.lock().unwrap().clone())
    }
}

fn empty_page() -> DailySpendPage {
    DailySpendPage {
        results: Vec::new(),
        metadata: DailySpendMetadata::default(),
    }
}

fn aggregate_state(
    database: Option<Arc<PostgresStore>>,
    reports: &Arc<FakeReports>,
) -> AggregateActivityState {
    let reporter: Arc<dyn ActivityReports> = Arc::clone(reports);
    let lookup = Arc::new(user_lookup().unwrap());
    AggregateActivityState::new(database, Some(lookup)).with_reporter(reporter)
}

pub(super) fn app(entity: Entity, reports: &Arc<FakeReports>) -> Router {
    routes(entity, aggregate_state(None, reports))
}

pub(super) fn merged_app(reports: &Arc<FakeReports>) -> Router {
    let mut router = Router::new();
    for entity in [
        Entity::User,
        Entity::Team,
        Entity::Tag,
        Entity::Organization,
        Entity::Customer,
        Entity::Agent,
    ] {
        router = router.merge(routes(entity, aggregate_state(None, reports)));
    }
    router
}

pub(super) fn database_app(
    entity: Entity,
    store: Arc<PostgresStore>,
    reports: &Arc<FakeReports>,
) -> Router {
    routes(entity, aggregate_state(Some(store), reports))
}

// production's dependency order: no reporter means the database handle is checked before any parameter
pub(super) fn app_without_database(entity: Entity) -> Router {
    let lookup = Arc::new(user_lookup().unwrap());
    routes(entity, AggregateActivityState::new(None, Some(lookup)))
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    pub(super) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).expect("the response is JSON")
    }

    pub(super) fn text(&self) -> String {
        str::from_utf8(&self.body)
            .expect("the response is UTF-8")
            .to_owned()
    }
}

pub(super) async fn get(app: &Router, identity: Option<&AuthContext>, uri: &str) -> Reply {
    send(app, Method::GET, identity, uri).await
}

pub(super) async fn post(app: &Router, identity: Option<&AuthContext>, uri: &str) -> Reply {
    send(app, Method::POST, identity, uri).await
}

async fn send(app: &Router, method: Method, identity: Option<&AuthContext>, uri: &str) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds");
    if let Some(context) = identity {
        request.extensions_mut().insert(context.clone());
    }
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        body: body.to_vec(),
    }
}

// the aggregated route and its search child differ only in the path suffix
macro_rules! activity_reply {
    ($name:ident, $suffix:literal) => {
        pub(super) async fn $name(
            app: &Router,
            identity: &AuthContext,
            prefix: &str,
            query: &str,
        ) -> Reply {
            let uri = format!("{prefix}{}?{query}", $suffix);
            get(app, Some(identity), &uri).await
        }
    };
}

activity_reply!(aggregated_reply, "/daily/activity/aggregated");
activity_reply!(search_reply, "/daily/activity/aggregated/search");

pub(super) async fn unauthenticated_statuses(app: &Router, paths: &[&str]) -> Vec<StatusCode> {
    let mut statuses = Vec::new();
    for path in paths {
        statuses.push(get(app, None, path).await.status);
    }
    statuses
}

pub(super) struct PrefixReply {
    pub(super) status: StatusCode,
    pub(super) reply: Reply,
}

macro_rules! activity_replies {
    ($name:ident, $reply:ident) => {
        pub(super) async fn $name(
            app: &Router,
            identity: &AuthContext,
            prefixes: &[&str],
            query: &str,
        ) -> Vec<PrefixReply> {
            let mut replies = Vec::new();
            for prefix in prefixes {
                let reply = $reply(app, identity, prefix, query).await;
                replies.push(PrefixReply {
                    status: reply.status,
                    reply,
                });
            }
            replies
        }
    };
}

activity_replies!(aggregated_replies, aggregated_reply);
activity_replies!(search_replies, search_reply);

#[derive(Debug, Deserialize)]
pub(super) struct ErrorEnvelope {
    pub(super) detail: ErrorDetail,
}

#[derive(Debug, Deserialize)]
pub(super) struct ErrorDetail {
    pub(super) error: String,
}

pub(super) fn error_message(reply: &Reply) -> String {
    reply.json::<ErrorEnvelope>().detail.error
}

#[derive(Debug, Deserialize)]
pub(super) struct ValidationEnvelope {
    pub(super) detail: Vec<ValidationIssue>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ValidationIssue {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) loc: [String; 2],
    pub(super) msg: String,
}

pub(super) fn validation_issues(reply: &Reply) -> Vec<ValidationIssue> {
    reply.json::<ValidationEnvelope>().detail
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(super) struct SearchBody {
    pub(super) api_keys: Vec<KeyRowBody>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(super) struct KeyRowBody {
    pub(super) api_key: String,
    pub(super) metrics: SpendMetrics,
    pub(super) metadata: KeyMetadata,
}

pub(super) fn amount(value: i64) -> Decimal {
    Decimal::from(value)
}

// a zero SpendMetrics a test then sets the fields it reads, the shape the spend crate's other tests use
pub(super) fn zero_metrics() -> SpendMetrics {
    SpendMetrics::default()
}

// every field set, and a different multiple of base in each, so a sum that drops, doubles or renames a field changes the total
pub(super) fn numbered_metrics(base: i64) -> SpendMetrics {
    SpendMetrics {
        spend: amount(base),
        flat_cost: amount(base.checked_mul(2).unwrap()),
        prompt_tokens: base.checked_mul(3).unwrap(),
        completion_tokens: base.checked_mul(4).unwrap(),
        cache_read_input_tokens: base.checked_mul(5).unwrap(),
        cache_creation_input_tokens: base.checked_mul(6).unwrap(),
        compression_saved_tokens: base.checked_mul(7).unwrap(),
        compression_savings_spend: amount(base.checked_mul(8).unwrap()),
        prompt_caching_savings_spend: amount(base.checked_mul(9).unwrap()),
        gateway_caching_savings: amount(base.checked_mul(10).unwrap()),
        autorouter_savings_spend: amount(base.checked_mul(11).unwrap()),
        total_tokens: base.checked_mul(12).unwrap(),
        successful_requests: base.checked_mul(13).unwrap(),
        failed_requests: base.checked_mul(14).unwrap(),
        api_requests: base.checked_mul(15).unwrap(),
        total_response_time_ms: base.checked_mul(16).unwrap(),
        timed_requests: base.checked_mul(17).unwrap(),
    }
}

pub(super) fn key_metadata(alias: &str) -> KeyMetadata {
    KeyMetadata {
        key_alias: Some(alias.to_owned()),
        team_id: None,
        user_id: None,
        user_email: None,
        key_exists: None,
    }
}

pub(super) fn daily(
    date: &str,
    api_keys: Vec<(&str, SpendMetrics, KeyMetadata)>,
) -> DailySpendData {
    let mut breakdown = BreakdownMetrics::default();
    for (api_key, metrics, metadata) in api_keys {
        breakdown.api_keys.insert(
            api_key.to_owned(),
            KeyMetricWithMetadata { metrics, metadata },
        );
    }
    DailySpendData {
        date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
        metrics: SpendMetrics::default(),
        breakdown,
    }
}

pub(super) fn page_of(results: Vec<DailySpendData>) -> DailySpendPage {
    DailySpendPage {
        results,
        metadata: DailySpendMetadata::default(),
    }
}

pub(super) fn a_page() -> DailySpendPage {
    page_of(vec![daily(
        "2026-09-01",
        vec![("sk-a", SpendMetrics::default(), key_metadata("Alpha"))],
    )])
}

// what the route read for one user query parameter, or None when it refused the value with a 422
pub(super) async fn resolved_calls(
    app: &Router,
    reports: &FakeReports,
    identity: &AuthContext,
    parameter: &str,
    text: &str,
) -> Option<Vec<AggregatedCall>> {
    let query = format!("{RANGE}&{parameter}={text}");
    let reply = aggregated_reply(app, identity, "/user", &query).await;
    if reply.status == StatusCode::UNPROCESSABLE_ENTITY {
        return None;
    }
    assert_eq!(reply.status, StatusCode::OK);
    Some(reports.aggregated_calls())
}

// the parsed timezone the route handed the resolver, or None when it answered 422
pub(super) async fn resolved_timezone(
    app: &Router,
    reports: &FakeReports,
    identity: &AuthContext,
    text: &str,
) -> Option<i64> {
    let calls = resolved_calls(app, reports, identity, "timezone", text).await?;
    calls[0].scope.as_ref().timezone_offset_minutes
}

// the parsed include_current_utc_day the route handed the resolver, or None when it answered 422
pub(super) async fn resolved_user_flag(
    app: &Router,
    reports: &FakeReports,
    identity: &AuthContext,
    text: &str,
) -> Option<bool> {
    let calls = resolved_calls(app, reports, identity, "include_current_utc_day", text).await?;
    Some(calls[0].scope.as_ref().include_current_utc_day)
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).expect("the captured log is UTF-8")
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (LogBuffer, impl tracing::Subscriber + Send + Sync + 'static) {
    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.clone())
        .finish();
    (logs, subscriber)
}

#[derive(Parser)]
struct TestEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Database {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Database {
    pub(super) async fn provision(seed: &str) -> Self {
        let url = TestEnvironment::parse_from(["aggregate-activity-routes-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        let store = Arc::new(PostgresStore { pool: Some(pool) });
        store
            .session()
            .await
            .unwrap()
            .batch_execute(seed)
            .await
            .unwrap();
        Self { fixture, store }
    }

    pub(super) fn store(&self) -> Arc<PostgresStore> {
        Arc::clone(&self.store)
    }

    pub(super) async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.fixture.close_async().await.unwrap();
    }
}
