#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_analytics::canonical_date::{PublicError, PublicErrorDetail};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use super::error::UserActivityError;
use super::get_user_daily_activity;
use super::metadata::{
    PostgresUserRows, UserMetadata, UserMetadataResolver, UserRows, UserRowsFuture,
};
use super::pages::{PageFailure, UserActivityPageRequest, UserActivityPages};
use super::query::{self, QueryIssue, UserActivityQuery};

const REASON: &str = "Non-admin users can only view their own spend data.";
const SERVICE_ACCOUNT: &str = "Service-account keys cannot query user analytics. Use a user-bound key, or call as a proxy admin.";
const SCHEMA: &str = r#"CREATE TABLE "LiteLLM_UserTable" ("user_id" TEXT PRIMARY KEY, "user_alias" TEXT, "user_email" TEXT)"#;
const INSERT_USER_SQL: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "user_alias") VALUES ($1, $2, $3)"#;

fn caller(user_id: Option<&str>, user_role: Option<UserRole>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(id) = user_id {
        fields.insert("user_id".to_owned(), JsonData::String(id.to_owned()));
    }
    if let Some(role) = user_role {
        fields.insert("user_role".to_owned(), JsonData::String(role.to_string()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn user(user_id: &str, email: Option<&str>, alias: Option<&str>) -> LiteLLMUserTable {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    if let Some(address) = email {
        fields.insert(
            "user_email".to_owned(),
            JsonData::String(address.to_owned()),
        );
    }
    if let Some(name) = alias {
        fields.insert("user_alias".to_owned(), JsonData::String(name.to_owned()));
    }
    let text = serde_json::to_string(&JsonData::Object(fields)).unwrap();
    serde_json::from_str(&text).unwrap()
}

struct FakeRows {
    users: Vec<LiteLLMUserTable>,
    requested: Arc<Mutex<Vec<Vec<String>>>>,
}

impl FakeRows {
    fn new(users: Vec<LiteLLMUserTable>) -> Self {
        Self {
            users,
            requested: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requested(&self) -> Vec<Vec<String>> {
        self.requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl UserRows for FakeRows {
    fn users_by_id(&self, ids: &[String]) -> UserRowsFuture<'_> {
        let selected = self
            .users
            .iter()
            .filter(|row| ids.contains(&row.user_id))
            .cloned()
            .collect::<Vec<_>>();
        let requested = Arc::clone(&self.requested);
        let lookup_ids = ids.to_vec();
        Box::pin(async move {
            requested
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(lookup_ids);
            Ok(selected)
        })
    }
}

#[derive(Clone, Default)]
struct FakePages {
    failure: Option<PageFailure>,
    resolve_ids: Option<Vec<Option<String>>>,
    seen: Arc<Mutex<Option<UserActivityPageRequest>>>,
}

impl FakePages {
    fn seen(&self) -> UserActivityPageRequest {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap()
    }
}

impl UserActivityPages for FakePages {
    type Page = String;

    fn page(
        &self,
        _database: &PostgresStore,
        request: &UserActivityPageRequest,
        users: UserMetadataResolver,
    ) -> impl Future<Output = Result<Self::Page, PageFailure>> + Send {
        let failure = self.failure.clone();
        let resolve_ids = self.resolve_ids.clone();
        let seen = Arc::clone(&self.seen);
        let recorded = request.clone();
        async move {
            *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(recorded);
            if let Some(ids) = resolve_ids {
                let _metadata = users.resolve(ids).await;
            }
            let Some(page_failure) = failure else {
                return Ok(String::from("page"));
            };
            Err(page_failure)
        }
    }
}

async fn run(
    query: &UserActivityQuery,
    auth: &UserAPIKeyAuth,
    pages: &FakePages,
) -> Result<String, UserActivityError> {
    let store = PostgresStore { pool: None };
    get_user_daily_activity(Some(&store), query, auth, pages).await
}

fn dated_query(user_id: Option<&str>) -> UserActivityQuery {
    UserActivityQuery {
        start_date: Some(String::from("2024-01-01")),
        end_date: Some(String::from("2024-01-31")),
        user_id: user_id.map(str::to_owned),
        ..UserActivityQuery::new()
    }
}

#[tokio::test]
async fn self_activity() {
    let pages = FakePages::default();
    let auth = caller(Some("alice"), Some(UserRole::InternalUser));
    run(&dated_query(Some("alice")), &auth, &pages)
        .await
        .unwrap();
    assert_eq!(pages.seen().entity_ids, Some(vec![String::from("alice")]));
}

#[tokio::test]
async fn omitted_user_uses_caller() {
    let pages = FakePages::default();
    let auth = caller(Some("alice"), Some(UserRole::InternalUser));
    run(&dated_query(None), &auth, &pages).await.unwrap();
    assert_eq!(pages.seen().entity_ids, Some(vec![String::from("alice")]));
}

#[tokio::test]
async fn admin_global() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    run(&dated_query(None), &auth, &pages).await.unwrap();
    assert_eq!(pages.seen().entity_ids, None);
}

#[tokio::test]
async fn admin_other_user() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    run(&dated_query(Some("bob")), &auth, &pages).await.unwrap();
    assert_eq!(pages.seen().entity_ids, Some(vec![String::from("bob")]));
}

#[tokio::test]
async fn admin_empty_id() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    run(&dated_query(Some("")), &auth, &pages).await.unwrap();
    assert_eq!(pages.seen().entity_ids, Some(vec![String::new()]));
}

#[tokio::test]
async fn unknown_user_empty() {
    let rows = Arc::new(FakeRows::new(Vec::new()));
    let source = Arc::clone(&rows);
    let resolver = UserMetadataResolver::new(source);
    let metadata = resolver.resolve(Vec::new()).await;
    assert!(metadata.is_empty());
    assert!(rows.requested().is_empty());
    let pages = FakePages {
        failure: None,
        resolve_ids: Some(Vec::new()),
        seen: Arc::new(Mutex::new(None)),
    };
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let page = run(&dated_query(Some("ghost")), &auth, &pages)
        .await
        .unwrap();
    assert_eq!(page, "page");
    assert_eq!(pages.seen().entity_ids, Some(vec![String::from("ghost")]));
}

#[tokio::test]
async fn service_account_denied() {
    let pages = FakePages::default();
    let auth = caller(None, None);
    let error = run(&dated_query(None), &auth, &pages).await.unwrap_err();
    assert_eq!(error.status_code(), 403);
    assert_eq!(error.to_string(), SERVICE_ACCOUNT);
    assert!(matches!(
        error,
        UserActivityError::Caller(ManagementGuardError::ServiceAccountAnalytics)
    ));
}

#[tokio::test]
async fn cross_user_denied() {
    let pages = FakePages::default();
    let auth = caller(Some("alice"), Some(UserRole::InternalUser));
    let error = run(&dated_query(Some("bob")), &auth, &pages)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 403);
    assert_eq!(error.to_string(), REASON);
    assert!(matches!(
        error,
        UserActivityError::Public {
            status_code: 403,
            ..
        }
    ));
}

#[tokio::test]
async fn missing_database() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let error = get_user_daily_activity(None, &dated_query(None), &auth, &pages)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 500);
    assert_eq!(
        error.to_string(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn missing_start_date() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let query = UserActivityQuery {
        end_date: Some(String::from("2024-01-31")),
        ..UserActivityQuery::new()
    };
    let error = run(&query, &auth, &pages).await.unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.to_string(), "Please provide start_date and end_date");
}

#[tokio::test]
async fn missing_end_date() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let query = UserActivityQuery {
        start_date: Some(String::from("2024-01-01")),
        ..UserActivityQuery::new()
    };
    let error = run(&query, &auth, &pages).await.unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.to_string(), "Please provide start_date and end_date");
}

#[test]
fn query_defaults() {
    let decoded = query::decode(None).unwrap();
    assert_eq!(decoded, UserActivityQuery::new());
    assert_eq!(decoded.page, 1);
    assert_eq!(decoded.page_size, 50);
    assert!(!decoded.include_current_utc_day);
    assert_eq!(decoded.model, None);
    assert_eq!(decoded.api_key_hash, None);
    assert_eq!(decoded.timezone, None);

    let filtered = query::decode(Some(
        "start_date=2024-01-01&end_date=2024-01-31&model=gpt-4o&api_key=sk-one&user_id=alice&timezone=480&include_current_utc_day=false",
    ))
    .unwrap();
    assert_eq!(filtered.start_date.as_deref(), Some("2024-01-01"));
    assert_eq!(filtered.end_date.as_deref(), Some("2024-01-31"));
    assert_eq!(filtered.model.as_deref(), Some("gpt-4o"));
    assert_eq!(filtered.api_key_hash.as_deref(), Some("sk-one"));
    assert_eq!(filtered.user_id.as_deref(), Some("alice"));
    assert_eq!(filtered.timezone, Some(480));
    assert!(!filtered.include_current_utc_day);
}

#[test]
fn page_bounds() {
    let low_page = query::decode(Some("page=0")).unwrap_err().0;
    assert_eq!(
        low_page,
        vec![QueryIssue {
            kind: "greater_than_equal",
            loc: ["query", "page"],
            msg: String::from("Input should be greater than or equal to 1"),
        }]
    );
    let low_size = query::decode(Some("page_size=0")).unwrap_err().0;
    assert_eq!(low_size[0].kind, "greater_than_equal");
    let high_size = query::decode(Some("page_size=1001")).unwrap_err().0;
    assert_eq!(
        high_size,
        vec![QueryIssue {
            kind: "less_than_equal",
            loc: ["query", "page_size"],
            msg: String::from("Input should be less than or equal to 1000"),
        }]
    );
    let text = query::decode(Some("page=nope")).unwrap_err().0;
    assert_eq!(text[0].kind, "int_parsing");
    let allowed = query::decode(Some("page=1&page_size=1000")).unwrap();
    assert_eq!(allowed.page, 1);
    assert_eq!(allowed.page_size, 1000);
    let smallest = query::decode(Some("page_size=1")).unwrap();
    assert_eq!(smallest.page_size, 1);
}

#[test]
fn integer_text_grammar() {
    let underscored = query::decode(Some("page_size=1_000")).unwrap();
    assert_eq!(underscored.page_size, 1000);

    let fraction = query::decode(Some("page=1.0")).unwrap();
    assert_eq!(fraction.page, 1);

    let digits = query::decode(Some("page=12")).unwrap();
    assert_eq!(digits.page, 12);

    let signed = query::decode(Some("page=%2B2&timezone=-90")).unwrap();
    assert_eq!(signed.page, 2);
    assert_eq!(signed.timezone, Some(-90));

    let spaced = query::decode(Some("page=%203%20&timezone=-1_000.000")).unwrap();
    assert_eq!(spaced.page, 3);
    assert_eq!(spaced.timezone, Some(-1000));

    let negative_page = query::decode(Some("page=-99999999999999999999"))
        .unwrap_err()
        .0;
    assert_eq!(negative_page.len(), 1);
    assert_eq!(negative_page[0].kind, "greater_than_equal");
    assert_eq!(negative_page[0].loc, ["query", "page"]);
}

#[rstest]
#[case::trailing_dot("1.")]
#[case::leading_dot(".5")]
#[case::exponent("1e3")]
#[case::leading_underscore("_1")]
#[case::trailing_underscore("1_")]
#[case::double_underscore("1__0")]
#[case::underscore_before_fraction("1_.0")]
#[case::underscore_after_fraction_dot("1._0")]
#[case::underscore_in_fraction("1.0_0")]
#[case::empty("")]
#[case::space_only("%20")]
#[case::hexadecimal("0x10")]
#[case::non_ascii_digits("%D9%A4%D9%A2")]
fn integer_text_rejections(#[case] spelling: &str) {
    let raw = format!("page={spelling}");
    let issues = query::decode(Some(&raw)).unwrap_err().0;
    assert_eq!(
        issues,
        vec![QueryIssue {
            kind: "int_parsing",
            loc: ["query", "page"],
            msg: String::from(
                "Input should be a valid integer, unable to parse string as an integer"
            ),
        }],
        "page={spelling}"
    );
}

#[test]
fn integer_text_clamps_past_i64() {
    let huge_page = query::decode(Some("page=99999999999999999999")).unwrap();
    assert_eq!(huge_page.page, i64::MAX);

    let huge_zone = query::decode(Some("timezone=99999999999999999999")).unwrap();
    assert_eq!(huge_zone.timezone, Some(i64::MAX));

    let low_zone = query::decode(Some("timezone=-99999999999999999999")).unwrap();
    assert_eq!(low_zone.timezone, Some(i64::MIN));

    let huge_size = query::decode(Some("page_size=99999999999999999999"))
        .unwrap_err()
        .0;
    assert_eq!(huge_size.len(), 1);
    assert_eq!(huge_size[0].kind, "less_than_equal");
    assert_eq!(huge_size[0].loc, ["query", "page_size"]);

    let low_size = query::decode(Some("page_size=-99999999999999999999"))
        .unwrap_err()
        .0;
    assert_eq!(low_size.len(), 1);
    assert_eq!(low_size[0].kind, "greater_than_equal");
}

#[test]
fn repeated_parameters_keep_the_last_value() {
    let last_valid = query::decode(Some("page=abc&page=2")).unwrap();
    assert_eq!(last_valid.page, 2);

    let last_invalid = query::decode(Some("page=2&page=abc")).unwrap_err().0;
    assert_eq!(last_invalid.len(), 1);
    assert_eq!(last_invalid[0].kind, "int_parsing");

    let model = query::decode(Some("model=first&model=second")).unwrap();
    assert_eq!(model.model.as_deref(), Some("second"));

    let size = query::decode(Some("page_size=1001&page_size=10")).unwrap();
    assert_eq!(size.page_size, 10);

    let last_size = query::decode(Some("page_size=10&page_size=1001"))
        .unwrap_err()
        .0;
    assert_eq!(last_size.len(), 1);
    assert_eq!(last_size[0].kind, "less_than_equal");
}

#[rstest]
#[case::zero("0", false)]
#[case::off("off", false)]
#[case::f("f", false)]
#[case::n("n", false)]
#[case::no("no", false)]
#[case::upper_no("NO", false)]
#[case::one("1", true)]
#[case::on("on", true)]
#[case::t("t", true)]
#[case::y("y", true)]
#[case::upper_y("Y", true)]
#[case::yes("yes", true)]
fn boolean_text_spellings(#[case] spelling: &str, #[case] expected: bool) {
    let raw = format!("include_current_utc_day={spelling}");
    let decoded = query::decode(Some(&raw)).unwrap();
    assert_eq!(decoded.include_current_utc_day, expected);
}

#[test]
fn boolean_text_is_not_trimmed() {
    let issues = query::decode(Some("include_current_utc_day=%20true%20"))
        .unwrap_err()
        .0;
    assert_eq!(issues[0].kind, "bool_parsing");
}

#[test]
fn issue_order_follows_the_declared_fields() {
    let issues = query::decode(Some(
        "page=abc&page_size=0&timezone=abc&include_current_utc_day=maybe",
    ))
    .unwrap_err()
    .0;
    let kinds: Vec<&str> = issues.iter().map(|issue| issue.kind).collect();
    assert_eq!(
        kinds,
        [
            "int_parsing",
            "greater_than_equal",
            "int_parsing",
            "bool_parsing"
        ]
    );

    let bounded_first = query::decode(Some("page=0&page_size=abc")).unwrap_err().0;
    let bounded_kinds: Vec<&str> = bounded_first.iter().map(|issue| issue.kind).collect();
    assert_eq!(bounded_kinds, ["greater_than_equal", "int_parsing"]);
}

// this corpus replay runs under the gate's replays_the_user_activity_query_corpus filter
#[rstest]
fn replays_the_user_activity_query_corpus(
    #[files("fuzz/corpus/user_activity_query/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    if let Ok(text) = str::from_utf8(&bytes) {
        drop(query::decode(Some(text)));
    }
}

#[tokio::test]
async fn model_key_filters() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let mut query = dated_query(None);
    query.model = Some(String::from("gpt-4o"));
    query.api_key_hash = Some(String::from("sk-one"));
    run(&query, &auth, &pages).await.unwrap();
    let request = pages.seen();
    assert_eq!(request.model.as_deref(), Some("gpt-4o"));
    assert_eq!(request.api_key_hash.as_deref(), Some("sk-one"));
}

#[tokio::test]
async fn timezone_current_day() {
    let pages = FakePages::default();
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let decoded = query::decode(Some(
        "start_date=2024-01-01&end_date=2024-01-31&timezone=480&include_current_utc_day=true",
    ))
    .unwrap();
    assert_eq!(decoded.timezone, Some(480));
    assert!(decoded.include_current_utc_day);
    run(&decoded, &auth, &pages).await.unwrap();
    let request = pages.seen();
    assert_eq!(request.timezone_offset_minutes, Some(480));
    assert!(request.include_current_utc_day);
}

#[tokio::test]
async fn http_error_preserved() {
    let pages = FakePages {
        failure: Some(PageFailure::Public(PublicError {
            status_code: 400,
            detail: PublicErrorDetail {
                error: String::from("start_date and end_date must be valid YYYY-MM-DD dates"),
            },
        })),
        resolve_ids: None,
        seen: Arc::new(Mutex::new(None)),
    };
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let error = run(&dated_query(None), &auth, &pages).await.unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(
        error.to_string(),
        "start_date and end_date must be valid YYYY-MM-DD dates"
    );
    assert!(matches!(
        error,
        UserActivityError::Public {
            status_code: 400,
            ..
        }
    ));
}

#[tokio::test]
async fn analytics_failure_logged() {
    let (logs, _guard) = capture_error_logs();
    let pages = FakePages {
        failure: None,
        resolve_ids: Some(vec![Some(String::from("alice"))]),
        seen: Arc::new(Mutex::new(None)),
    };
    let auth = caller(None, Some(UserRole::ProxyAdmin));
    let store = PostgresStore { pool: None };
    let error = get_user_daily_activity(Some(&store), &dated_query(None), &auth, &pages)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 500);
    assert!(
        error
            .to_string()
            .starts_with("Failed to fetch analytics: No DB Connected"),
        "{error}"
    );
    let captured = logs.contents();
    assert!(captured.contains("/spend/daily/analytics: Exception occured - "));
    assert!(captured.contains("No DB Connected"));
}

#[tokio::test]
async fn distinct_page_users() {
    let rows = Arc::new(FakeRows::new(vec![
        user("alice", Some("alice@example.com"), None),
        user("bob", None, Some("Bob")),
    ]));
    let source = Arc::clone(&rows);
    let resolver = UserMetadataResolver::new(source);
    let metadata = resolver
        .resolve(vec![
            Some(String::from("alice")),
            None,
            Some(String::new()),
            Some(String::from("alice")),
            Some(String::from("bob")),
        ])
        .await;
    assert_eq!(
        rows.requested(),
        vec![vec![String::from("alice"), String::from("bob")]]
    );
    assert_eq!(
        metadata
            .get("alice")
            .and_then(|fields| fields.get("user_email")),
        Some(&Json::Text(String::from("alice@example.com")))
    );
    assert_eq!(
        metadata
            .get("bob")
            .and_then(|fields| fields.get("user_alias")),
        Some(&Json::Text(String::from("Bob")))
    );
}

#[tokio::test]
async fn no_page_users_skips_lookup() {
    let rows = Arc::new(FakeRows::new(vec![user(
        "alice",
        Some("alice@example.com"),
        None,
    )]));
    let source = Arc::clone(&rows);
    let resolver = UserMetadataResolver::new(source);
    let metadata = resolver.resolve(vec![None, Some(String::new())]).await;
    assert!(metadata.is_empty());
    assert!(rows.requested().is_empty());
}

#[tokio::test]
async fn email_alias_nulls() {
    let (fixture, pool) = database().await;
    insert_user(&pool, "alice", Some("alice@example.com"), None).await;
    insert_user(&pool, "bob", None, Some("Bob")).await;
    insert_user(&pool, "carol", Some("carol@example.com"), Some("Carol")).await;
    let resolver = metadata_resolver(&pool);
    let metadata: UserMetadata = resolver
        .resolve(vec![
            Some(String::from("alice")),
            Some(String::from("bob")),
            Some(String::from("carol")),
        ])
        .await;
    assert_eq!(
        metadata["alice"]["user_email"],
        Json::Text(String::from("alice@example.com"))
    );
    assert_eq!(metadata["alice"]["user_alias"], Json::Null);
    assert_eq!(metadata["bob"]["user_email"], Json::Null);
    assert_eq!(
        metadata["bob"]["user_alias"],
        Json::Text(String::from("Bob"))
    );
    assert_eq!(
        metadata["carol"]["user_email"],
        Json::Text(String::from("carol@example.com"))
    );
    assert_eq!(
        metadata["carol"]["user_alias"],
        Json::Text(String::from("Carol"))
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn missing_metadata_user() {
    let (fixture, pool) = database().await;
    insert_user(&pool, "alice", Some("alice@example.com"), None).await;
    let resolver = metadata_resolver(&pool);
    let metadata = resolver
        .resolve(vec![
            Some(String::from("alice")),
            Some(String::from("ghost")),
        ])
        .await;
    assert_eq!(metadata.len(), 1);
    assert!(metadata.contains_key("alice"));
    assert!(!metadata.contains_key("ghost"));
    close(fixture, pool).await;
}

fn metadata_resolver(pool: &Pool) -> UserMetadataResolver {
    UserMetadataResolver::new(Arc::new(PostgresUserRows {
        store: PostgresStore {
            pool: Some(pool.clone()),
        },
    }))
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["b798-user-activity-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(2)
        .build()
        .expect("the database pool");
    (fixture, pool)
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn execute(pool: &Pool, statement: &str, parameters: &[&(dyn ToSql + Sync)]) {
    let client = pool.get().await.expect("a fixture connection");
    client
        .execute(statement, parameters)
        .await
        .expect("the fixture statement");
}

async fn insert_user(pool: &Pool, user_id: &str, email: Option<&str>, alias: Option<&str>) {
    let parameters: [&(dyn ToSql + Sync); 3] = [&user_id, &email, &alias];
    execute(pool, INSERT_USER_SQL, &parameters).await;
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes).unwrap().to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// a subscriber that keeps only error events, so a line it captures was logged at error level
fn capture_error_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::ERROR)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
