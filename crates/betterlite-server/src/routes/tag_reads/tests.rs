#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the daily activity scenario provisions one database and reads its page"
)]

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_auth::admitted_key;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use betterlite_postgres_fixture::seed::FixtureSeed;
use betterlite_server_management::organization_activity::DailyActivityFailure;
use betterlite_server_management::tag_reads::error::TagReadError;
use betterlite_server_management::tag_reads::ports::{
    TagDailyActivity, TagDailyActivityRequest, TagReadStore,
};
use betterlite_server_management::tag_reads::records::{DynamicTagGroup, StoredTagRow};
use betterlite_server_management::tag_reads::scope::TagApiKeyFilter;
use chrono::{DateTime, FixedOffset, NaiveDate};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::TagReadState;
use super::daily::DatabaseTagDailyActivity;
use super::http;
use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match;
use crate::routes;
use crate::routes::tests::{empty_config, state_for};

#[derive(Default)]
struct Store {
    tokens: Mutex<Vec<String>>,
    stored: Mutex<Vec<StoredTagRow>>,
    groups: Mutex<Vec<DynamicTagGroup>>,
    stored_filters: Mutex<Vec<Option<Vec<String>>>>,
    group_filters: Mutex<Vec<Option<Vec<String>>>>,
}

#[async_trait]
impl TagReadStore for Store {
    async fn user_tokens(&self, _user_id: &str) -> Result<Vec<String>, TagReadError> {
        Ok(self.tokens.lock().expect("store lock").clone())
    }

    async fn stored_tags(
        &self,
        names: Option<&[String]>,
    ) -> Result<Vec<StoredTagRow>, TagReadError> {
        let filter = names.map(<[String]>::to_vec);
        self.stored_filters
            .lock()
            .expect("store lock")
            .push(filter.clone());
        let rows = self.stored.lock().expect("store lock").clone();
        Ok(match filter {
            None => rows,
            Some(wanted) => rows
                .into_iter()
                .filter(|row| wanted.contains(&row.tag_name))
                .collect(),
        })
    }

    async fn dynamic_tag_groups(
        &self,
        api_keys: Option<&[String]>,
        _start_date: Option<&str>,
        _end_date: Option<&str>,
    ) -> Result<Vec<DynamicTagGroup>, TagReadError> {
        self.group_filters
            .lock()
            .expect("store lock")
            .push(api_keys.map(<[String]>::to_vec));
        Ok(self.groups.lock().expect("store lock").clone())
    }
}

#[derive(Default)]
struct Activity {
    requests: Mutex<Vec<TagDailyActivityRequest>>,
}

#[async_trait]
impl TagDailyActivity for Activity {
    async fn daily_activity(
        &self,
        request: TagDailyActivityRequest,
    ) -> Result<DailySpendPage, DailyActivityFailure> {
        self.requests.lock().expect("activity lock").push(request);
        Ok(DailySpendPage {
            results: Vec::new(),
            metadata: DailySpendMetadata::default(),
        })
    }
}

fn mounted(store: Option<Arc<Store>>, activity: Option<Arc<Activity>>) -> Router {
    let store_port: Option<Arc<dyn TagReadStore>> = match store {
        None => None,
        Some(fake) => Some(fake),
    };
    let activity_port: Option<Arc<dyn TagDailyActivity>> = match activity {
        None => None,
        Some(fake) => Some(fake),
    };
    http::mount(Arc::new(TagReadState {
        store: store_port,
        activity: activity_port,
    }))
}

fn auth_key(user_id: &str, role: UserRole, api_key: &str) -> UserAPIKeyAuth {
    let fields = BTreeMap::from([
        ("api_key".to_owned(), JsonData::String(api_key.to_owned())),
        ("user_id".to_owned(), JsonData::String(user_id.to_owned())),
        ("user_role".to_owned(), JsonData::String(role.to_string())),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key builds")
}

fn caller(key: &UserAPIKeyAuth) -> AuthContext {
    AuthContext {
        principal: principal_from_key(
            key,
            Projection {
                auth_method: AuthMethod::ApiKey,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        ),
    }
}

fn request(method: Method, uri: &str, auth: Option<AuthContext>, body: Body) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(context) = auth {
        builder = builder.extension(context);
    }
    builder.body(body).expect("the request builds")
}

fn get(uri: &str, auth: Option<AuthContext>) -> Request<Body> {
    request(Method::GET, uri, auth, Body::empty())
}

fn info(body: &'static str, auth: Option<AuthContext>) -> Request<Body> {
    request(
        Method::POST,
        "/tag/info",
        auth,
        Body::from_static(body.as_bytes()),
    )
}

async fn body_of(response: Response) -> Bytes {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads")
}

fn timestamp(text: &str) -> Timestamp {
    Timestamp::Aware(DateTime::<FixedOffset>::parse_from_rfc3339(text).unwrap())
}

fn stored_row(name: &str) -> StoredTagRow {
    StoredTagRow {
        tag_name: String::from(name),
        description: Some(String::from("daily reports")),
        models: None,
        model_info: None,
        created_at: timestamp("2026-01-02T03:04:05Z"),
        updated_at: timestamp("2026-01-03T04:05:06Z"),
        created_by: Some(String::from("admin")),
        litellm_budget_table: None,
    }
}

fn dynamic_group(name: &str, created_at: &str, updated_at: &str) -> DynamicTagGroup {
    DynamicTagGroup {
        tag: String::from(name),
        created_at: Some(timestamp(created_at)),
        updated_at: Some(timestamp(updated_at)),
    }
}

#[tokio::test]
async fn missing_callers_get_the_auth_error() {
    let application = mounted(Some(Arc::new(Store::default())), None);
    let list = application
        .clone()
        .oneshot(get("/tag/list", None))
        .await
        .expect("the router answers");
    assert_eq!(list.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        &*body_of(list).await,
        br#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#
    );
    let info_response = application
        .oneshot(info(r#"{"names":["team-alpha"]}"#, None))
        .await
        .expect("the router answers");
    assert_eq!(info_response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn reads_answer_500_without_a_database() {
    let key = auth_key("admin", UserRole::ProxyAdmin, "sk-admin");
    let application = mounted(None, None);
    let list = application
        .clone()
        .oneshot(get("/tag/list", Some(caller(&key))))
        .await
        .expect("the router answers");
    assert_eq!(list.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        &*body_of(list).await,
        br#"{"detail":"Database not connected"}"#
    );
    let info_response = application
        .oneshot(info(r#"{"names":["team-alpha"]}"#, Some(caller(&key))))
        .await
        .expect("the router answers");
    assert_eq!(info_response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        &*body_of(info_response).await,
        br#"{"detail":"Database not connected"}"#
    );
}

// tag_management_endpoints registers /tag/info and no admitted route table carries it
#[test]
fn tag_info_is_admitted() {
    route_match::admit("/tag/info", "POST").unwrap();
}

#[tokio::test]
async fn tag_info_passes_the_route_match_stage() {
    let router = routes::router(
        state_for(&empty_config()),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = router
        .oneshot(request(Method::POST, "/tag/info", None, Body::empty()))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn info_answers_the_name_keyed_map() {
    let store = Arc::new(Store::default());
    store
        .stored
        .lock()
        .expect("store lock")
        .push(stored_row("team-alpha"));
    let key = auth_key("admin", UserRole::ProxyAdmin, "sk-admin");
    let response = mounted(Some(store), None)
        .oneshot(info(r#"{"names":["team-alpha"]}"#, Some(caller(&key))))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &*body_of(response).await,
        br#"{"team-alpha":{"name":"team-alpha","description":"daily reports","models":null,"model_info":{},"created_at":"2026-01-02T03:04:05+00:00","updated_at":"2026-01-03T04:05:06+00:00","created_by":"admin"}}"#
    );
}

#[tokio::test]
async fn list_answers_stored_then_dynamic_under_the_callers_scope() {
    let store = Arc::new(Store::default());
    store
        .stored
        .lock()
        .expect("store lock")
        .push(stored_row("team-beta"));
    store.groups.lock().expect("store lock").extend([
        dynamic_group("team-alpha", "2026-01-05T00:00:00Z", "2026-01-06T00:00:00Z"),
        dynamic_group("team-beta", "2026-01-07T00:00:00Z", "2026-01-08T00:00:00Z"),
    ]);
    store
        .tokens
        .lock()
        .expect("store lock")
        .push(String::from("sk-owned"));
    let key = auth_key("user-1", UserRole::InternalUser, "sk-test");
    let hashed = admitted_key::key_identity(&key)
        .token_hash
        .expect("the key hashes")
        .to_owned();
    let response = mounted(Some(Arc::clone(&store)), None)
        .oneshot(get("/tag/list", Some(caller(&key))))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &*body_of(response).await,
        br#"[{"name":"team-beta","description":"daily reports","models":null,"model_info":{},"created_at":"2026-01-02T03:04:05+00:00","updated_at":"2026-01-03T04:05:06+00:00","created_by":"admin"},{"name":"team-alpha","description":"This is just a spend tag that was passed dynamically in a request. It does not control any LLM models.","models":null,"created_at":"2026-01-05T00:00:00.000Z","updated_at":"2026-01-06T00:00:00.000Z"}]"#
    );
    let mut expected = vec![hashed, String::from("sk-owned")];
    expected.sort();
    assert_eq!(
        *store.group_filters.lock().expect("store lock"),
        vec![Some(expected)]
    );
    assert_eq!(
        *store.stored_filters.lock().expect("store lock"),
        vec![Some(vec![
            String::from("team-alpha"),
            String::from("team-beta")
        ])]
    );
}

#[tokio::test]
async fn daily_activity_requests_reach_the_port() {
    let activity = Arc::new(Activity::default());
    let key = auth_key("admin", UserRole::ProxyAdmin, "sk-admin");
    let response = mounted(
        Some(Arc::new(Store::default())),
        Some(Arc::clone(&activity)),
    )
    .oneshot(get(
        "/tag/daily/activity?tags=red,blue&page=2&page_size=5",
        Some(caller(&key)),
    ))
    .await
    .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        *activity.requests.lock().expect("activity lock"),
        vec![TagDailyActivityRequest {
            tags: Some(vec![String::from("red"), String::from("blue")]),
            start_date: None,
            end_date: None,
            model: None,
            api_key: TagApiKeyFilter::Requested(None),
            page: 2_i64,
            page_size: 5_i64,
        }]
    );
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const DAILY_TAG_ROW_SQL: &str = r#"
INSERT INTO "LiteLLM_DailyTagSpend"
    (id, tag, date, api_key, model, spend, prompt_tokens, completion_tokens, api_requests, successful_requests, updated_at)
VALUES
    ('row-1', 'red', '2026-01-01', '', 'gpt-4o', 2.5, 10, 5, 2, 2, CURRENT_TIMESTAMP),
    ('row-2', 'red', '2026-01-02', 'sk-alpha', 'gpt-4o', 7.5, 6, 2, 3, 3, CURRENT_TIMESTAMP),
    ('row-3', 'red', '2026-01-02', 'sk-beta', 'gpt-4o', 4.0, 3, 1, 2, 2, CURRENT_TIMESTAMP);
"#;

#[tokio::test]
async fn daily_activity_reads_the_tag_table() {
    let url = Environment::parse_from(["tag-read-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_name_generator(
        url.as_ref(),
        &FixtureSeed::default(),
        &mut RandomDatabaseName,
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    {
        let client = pool.get().await.unwrap();
        client.batch_execute(DAILY_TAG_ROW_SQL).await.unwrap()
    };
    let activity = DatabaseTagDailyActivity {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };
    let page = activity
        .daily_activity(TagDailyActivityRequest {
            tags: Some(vec![String::from("red")]),
            start_date: Some(String::from("2026-01-01")),
            end_date: Some(String::from("2026-01-01")),
            model: None,
            api_key: TagApiKeyFilter::Requested(None),
            page: 1_i64,
            page_size: 10_i64,
        })
        .await
        .unwrap();
    assert_eq!(page.results.len(), 1);
    assert_eq!(
        page.results[0].date,
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
    );
    assert_eq!(
        page.results[0].metrics.spend,
        "2.5".parse::<Decimal>().unwrap()
    );
    assert_eq!(page.metadata.total_spend, "2.5".parse::<Decimal>().unwrap());
    assert_eq!(page.metadata.total_api_requests, 2_i64);
    assert_eq!(page.metadata.total_pages, 1_i64);
    assert!(!page.metadata.has_more);
    let filtered = activity
        .daily_activity(TagDailyActivityRequest {
            tags: Some(vec![String::from("red")]),
            start_date: Some(String::from("2026-01-02")),
            end_date: Some(String::from("2026-01-02")),
            model: None,
            api_key: TagApiKeyFilter::Requested(Some(String::from("sk-alpha"))),
            page: 1_i64,
            page_size: 10_i64,
        })
        .await
        .unwrap();
    assert_eq!(filtered.results.len(), 1);
    assert_eq!(
        filtered.results[0].metrics.spend,
        "7.5".parse::<Decimal>().unwrap()
    );
    assert_eq!(
        filtered.metadata.total_spend,
        "7.5".parse::<Decimal>().unwrap()
    );
    assert_eq!(filtered.metadata.total_api_requests, 3_i64);
    pool.close();
    fixture.close_async().await.unwrap();
}
