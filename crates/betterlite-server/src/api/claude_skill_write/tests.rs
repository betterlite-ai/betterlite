#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::fs::{read, read_dir};
use std::path::PathBuf;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::{Extension, Router};
use betterlite_anthropic::skills::wire::{DeleteSkillResponse, Skill};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::skills::search::{SkillSearchHit, SkillSearchOutcome};
use betterlite_core::skills::store::StoreError;
use betterlite_db::schema_identity_history::SCHEMA_UPDATE;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use clap::Parser;
use deadpool_postgres::{Manager, Pool, Runtime};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::app::inference::skill_calls::error::SkillCallError;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

use super::error::WriteError;
use super::search::{SkillSearch, search_response};
use super::{Field, arguments, decode_claude_skill_write, form, mount, resolve};

const HOSTED: &str = "/v1/skills?custom_llm_provider=litellm_proxy";
const ALICE: &str = r#"{"user_id":"alice"}"#;
const BOB: &str = r#"{"user_id":"bob"}"#;
const CREATE: &str = concat!(
    "--abc\r\nContent-Disposition: form-data; name=\"display_title\"\r\n\r\nReport\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\nDaily\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"instructions\"\r\n\r\nRead logs\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n",
    "{\"topic\":\"news\",\"user_api_key_user_id\":\"bob\"}\r\n--abc--\r\n"
);
const CONTENT: &str = "application/x-www-form-urlencoded";
const MASTER: &str = "Bearer sk-test-master";
const DELETE: &str = "/v1/skills/skill_a";
const FILES: &str = concat!(
    "--abc\r\nContent-Disposition: form-data; name=\"display_title\"\r\n\r\nReport\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"files[]\"; filename=\"day.zip\"\r\n",
    "Content-Type: application/zip\r\n\r\ndaily-data\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"files[]\"; filename=\"week.zip\"\r\n",
    "Content-Type: application/zip\r\n\r\nweekly-data\r\n--abc--\r\n"
);

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn server(url: Option<&SecretString>, settings: &str) -> Arc<ServerState> {
    let lookup = BTreeMap::from([
        ("EMBED".to_owned(), "rank".to_owned()),
        ("ANTHROPIC_API_KEY".to_owned(), "config-key".to_owned()),
    ]);
    // route_request answers a skill call without a model only while a router is installed
    let models = if settings.contains("model_list") {
        ""
    } else {
        "model_list: [{model_name: unused, litellm_params: {model: openai/gpt-4o, api_key: sk-unused}}]\n"
    };
    let mut config = ConfigLoader { lookup }
        .load(&format!(
            "{models}general_settings:\n  master_key: sk-test-master\n{settings}"
        ))
        .unwrap();
    config.sections.database_urls.config_url = url.cloned();
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    state
        .shared
        .router
        .install_from_config(&state.config, false, construction)
        .unwrap();
    state
}

async fn database(settings: &str) -> (PostgresFixture, Pool, Arc<ServerState>) {
    let url = Environment::parse_from(["skills"])
        .url
        .map(SecretString::from);
    let schema = from_utf8(SCHEMA_UPDATE.bytes).unwrap().to_owned();
    let mut task = PostgresFixture::provision_with_statements(url.as_ref(), vec![schema]);
    let fixture = task.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(2)
        .runtime(Runtime::Tokio1)
        .build()
        .unwrap();
    let state = server(Some(&fixture.options.url), settings);
    (fixture, pool, state)
}

async fn close(pool: Pool, fixture: PostgresFixture) {
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    read_reply(response).await
}

async fn read_reply(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn hosted(state: &Arc<ServerState>, user: &str) -> Router {
    mount(state, ApiLimits::default()).layer(Extension(caller_through_key_stage(user)))
}

async fn create(app: &Router) -> Skill {
    let request = Request::post(HOSTED)
        .header("content-type", "multipart/form-data; boundary=abc")
        .body(Body::from(CREATE))
        .unwrap();
    let (status, text) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn ignores_non_form() {
    let (input, files) =
        form::decode(CREATE.as_bytes(), "application/json", &ApiLimits::default()).unwrap();
    assert!(input.fields.is_empty());
    assert!(files.is_empty());
}

#[tokio::test]
async fn invalid_upload() {
    let state = server(None, "");
    let request = Request::post(HOSTED)
        .header("content-type", "multipart/form-data")
        .body(Body::from(FILES))
        .unwrap();
    let (status, _) = send(&hosted(&state, ALICE), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn skill_create() {
    let (fixture, pool, state) = database("").await;
    let app = hosted(&state, ALICE);
    let skill = create(&app).await;
    assert!(skill.id.starts_with("litellm_skill_"));
    assert_eq!(skill.display_title.as_deref(), Some("Report"));
    assert_eq!(skill.description.as_deref(), Some("Daily"));
    assert_eq!(skill.r#type, "skill");
    assert_eq!(skill.source, "custom");
    let sql = r#"SELECT created_by, instructions, metadata::text FROM "LiteLLM_SkillsTable" WHERE skill_id=$1"#;
    let client = pool.get().await.unwrap();
    let row = client.query_one(sql, &[&skill.id]).await.unwrap();
    drop(client);
    assert_eq!(row.get::<_, String>(0), "alice");
    assert_eq!(row.get::<_, String>(1), "Read logs");
    let metadata = row.get::<_, String>(2);
    let parsed = serde_json::from_str::<Field>(&metadata).unwrap();
    assert_eq!(
        parsed,
        serde_json::from_str::<Field>(r#"{"topic":"news"}"#).unwrap()
    );
    drop((app, state));
    close(pool, fixture).await;
}

#[tokio::test]
async fn duplicate_skill() {
    let (fixture, pool, state) = database("").await;
    let caller = caller_through_key_stage(ALICE);
    let internal = caller.principal.source_key.0.unwrap();
    let app = mount(&state, ApiLimits::default()).layer(Extension(internal));
    let first = create(&app).await;
    let second = create(&app).await;
    assert_eq!(first.display_title, second.display_title);
    assert_ne!(first.id, second.id);
    let client = pool.get().await.unwrap();
    let sql = r#"SELECT skill_id FROM "LiteLLM_SkillsTable" WHERE display_title='Report'"#;
    assert_eq!(client.query(sql, &[]).await.unwrap().len(), 2);
    drop(client);
    drop((app, state));
    close(pool, fixture).await;
}

#[tokio::test]
async fn skill_delete_owner() {
    let (fixture, pool, state) = database("").await;
    let app = hosted(&state, ALICE);
    let skill = create(&app).await;
    let path = format!("/v1/skills/{}?custom_llm_provider=anthropic", skill.id);
    let body = r#"{"skill_id":"other","custom_llm_provider":"litellm_proxy","metadata":null}"#;
    let request = Request::delete(path).body(Body::from(body)).unwrap();
    let (status, text) = send(&app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let deleted: DeleteSkillResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(deleted.id, skill.id);
    assert_eq!(deleted.r#type, "skill_deleted");
    let sql = r#"SELECT skill_id FROM "LiteLLM_SkillsTable""#;
    let rows = pool.get().await.unwrap().query(sql, &[]).await.unwrap();
    assert!(rows.is_empty());
    drop((app, state));
    close(pool, fixture).await;
}

#[tokio::test]
async fn skill_delete_denied() {
    let (fixture, pool, state) = database("").await;
    let app = hosted(&state, BOB);
    let skill = create(&hosted(&state, ALICE)).await;
    let path = format!("/v1/skills/{}?custom_llm_provider=litellm_proxy", skill.id);
    let body = r#"{"metadata":{"user_api_key_auth":{"user_id":"alice"}}}"#;
    let request = Request::delete(path).body(Body::from(body)).unwrap();
    let (status, text) = send(&app, request).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    assert!(
        text.contains(r#""type":"internal_server_error","param":null,"code":"500""#),
        "{text}"
    );
    let sql = r#"SELECT created_by FROM "LiteLLM_SkillsTable" WHERE skill_id=$1"#;
    let client = pool.get().await.unwrap();
    let row = client.query_one(sql, &[&skill.id]).await.unwrap();
    drop(client);
    assert_eq!(row.get::<_, String>(0), "alice");
    drop((app, state));
    close(pool, fixture).await;
}

fn write(method: &str, path: &str, auth: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(key) = auth {
        builder = builder.header("authorization", key);
    }
    if method == "POST" {
        return builder
            .header("content-type", "multipart/form-data; boundary=abc")
            .body(Body::from(FILES))
            .unwrap();
    }
    builder.body(Body::empty()).unwrap()
}

#[rstest]
#[case::post(
    "POST",
    "/v1/skills",
    r#"{"id":"skill_a","created_at":"then","updated_at":"now","source":"custom"}"#
)]
#[case::delete("DELETE", DELETE, r#"{"id":"skill_a","type":"skill_deleted"}"#)]
#[tokio::test]
async fn route_aliases(#[case] method: &str, #[case] path: &str, #[case] response: &str) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], response),
        Duration::ZERO,
    )
    .unwrap();
    let settings = format!(
        "environment_variables:\n  ANTHROPIC_API_BASE: ''\n  ANTHROPIC_BASE_URL: http://{}\n",
        upstream.address
    );
    let state = server(None, &settings);
    let app = router(state, Router::new(), Router::new());
    let (status, text) = send(&app, write(method, path, Some(MASTER))).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains(r#""id":"skill_a""#));
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with(&format!("{method} {path} ")));
    assert!(sent.head.to_lowercase().contains("x-api-key: config-key"));
    if method == "POST" {
        assert!(sent.body.contains("Report"));
        assert_eq!(sent.body.matches("name=\"files[]\"").count(), 2);
        assert!(sent.body.contains("day.zip"));
        assert!(sent.body.contains("daily-data"));
        assert!(sent.body.contains("week.zip"));
        assert!(sent.body.contains("weekly-data"));
    }
}

#[rstest]
#[case::post("POST", "/v1/skills")]
#[case::delete("DELETE", DELETE)]
#[tokio::test]
async fn auth_missing(#[case] method: &str, #[case] path: &str) {
    let state = server(None, "");
    let app = router(state, Router::new(), Router::new());
    let (status, text) = send(&app, write(method, path, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        text.contains(r#""type":"auth_error","param":"None","code":"401""#),
        "{text}"
    );
}

#[rstest]
#[case::post("POST", "/v1/skills")]
#[case::delete("DELETE", DELETE)]
#[tokio::test]
async fn auth_invalid(#[case] method: &str, #[case] path: &str) {
    let state = server(None, "");
    let app = router(state, Router::new(), Router::new());
    let (status, text) = send(&app, write(method, path, Some("Bearer sk-invalid"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        text.contains(r#""type":"no_db_connection","param":null,"code":"400""#),
        "{text}"
    );
}

#[rstest]
#[case::unset("{}", None)]
#[case::explicit("{skill_search_embedding_model: large}", Some("large"))]
#[case::environment("{skill_search_embedding_model: os.environ/EMBED}", Some("rank"))]
#[tokio::test]
async fn loads_settings(#[case] fields: &str, #[case] model: Option<&str>) {
    let state = server(None, &format!("litellm_settings: {fields}"));
    let search = SkillSearch::new(&state);
    assert_eq!(search.model.as_deref(), model);
}

#[rstest]
#[case::unsupported("anthropic", "skill_search_unsupported_provider")]
#[case::unconfigured("litellm_proxy", "skill_search_not_configured")]
#[tokio::test]
async fn invalid_skill_search(#[case] provider: &str, #[case] code: &str) {
    let (fixture, pool, state) = database("").await;
    let search = SkillSearch::new(&state);
    let caller = caller_through_key_stage(ALICE);
    let response = search
        .run(&caller.principal, Some(provider), "logs", 5)
        .await
        .into_response();
    let (status, text) = read_reply(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        text.starts_with(&format!(r#"{{"detail":{{"error":"{code}","message":""#)),
        "{text}"
    );
    drop((search, state));
    close(pool, fixture).await;
}

#[tokio::test]
async fn search_without_source_key() {
    let settings = "litellm_settings: {skill_search_embedding_model: rank}\nmodel_list: [{model_name: rank, litellm_params: {model: openai/text-embedding-3-small, api_key: sk-test}}]";
    let (fixture, pool, state) = database(settings).await;
    let mut search = SkillSearch::new(&state);
    let mut caller = caller_through_key_stage(ALICE).principal;
    caller.source_key.0 = None;
    let page = search
        .run(&caller, Some("litellm_proxy"), "logs", 5)
        .await
        .unwrap();
    assert!(page.0.0.data.is_empty());
    search.store = Err(Arc::new(StoreError::NoDatabase));
    let failure = search.run(&caller, None, "logs", 5).await.unwrap_err();
    assert_eq!(
        failure.source().unwrap().to_string(),
        StoreError::NoDatabase.to_string()
    );
    assert_eq!(
        failure.into_response().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    drop((search, state));
    close(pool, fixture).await;
}

#[tokio::test]
async fn search_unavailable() {
    let outcome = SkillSearchOutcome::EmbeddingFailed {
        reason: "offline".to_owned(),
    };
    let (status, text) = read_reply(search_response(outcome).into_response()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        text,
        r#"{"detail":{"error":"skill_search_unavailable","message":"offline"}}"#
    );
}

#[test]
fn ranked_search() {
    let skill = serde_json::from_str(r#"{"skill_id":"one","source":"","display_title":"First","description":"Doc","instructions":"secret","created_at":"2025-01-01T10:00:00","latest_version":"3"}"#).unwrap();
    let hit = SkillSearchHit {
        skill,
        score: 0.75_f64,
    };
    let response = search_response(SkillSearchOutcome::Hits(vec![hit]))
        .unwrap()
        .0;
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"data":[{"id":"one","created_at":"2025-01-01T10:00:00","display_title":"First","latest_version":"3","source":"custom","type":"skill","updated_at":"","description":"Doc","search_score":0.75}],"next_page":null,"has_more":false}"#
    );
}

#[rstest]
#[case::body(r#"{"model":"body"}"#, Some("query"), Some("header"), Some("body"))]
#[case::query(r#"{"model":null}"#, Some("query"), Some("header"), Some("query"))]
#[case::header("{}", None, Some("header"), Some("header"))]
#[case::unset("", None, None, None)]
#[case::empty(r#"{"model":""}"#, Some("query"), None, Some(""))]
fn model_selection(
    #[case] body: &str,
    #[case] query: Option<&str>,
    #[case] header: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut input = decode_claude_skill_write(body.as_bytes(), &ApiLimits::default()).unwrap();
    let path = query.map_or_else(
        || DELETE.to_owned(),
        |model| format!("{DELETE}?model=before&model={model}"),
    );
    let mut builder = Request::delete(path);
    if let Some(value) = header {
        builder = builder.header("x-litellm-model", value);
    }
    let request = builder.body(()).unwrap();
    resolve(&mut input, request.uri(), request.headers());
    assert_eq!(input.routing.model.as_deref(), expected);
    let caller = caller_through_key_stage(ALICE);
    let args = arguments(input, &caller.principal, "base", ApiLimits::default()).unwrap();
    let selected = expected.map(|model| Field::Text(model.to_owned()));
    assert_eq!(args.get("model"), selected.as_ref());
    assert_eq!(
        args.get("custom_llm_provider"),
        Some(&Field::Text("anthropic".to_owned()))
    );
}

#[test]
fn null_metadata() {
    let caller = caller_through_key_stage(ALICE);
    let limits = ApiLimits::default();
    let prepare = |body: &[u8]| {
        let input = decode_claude_skill_write(body, &limits).unwrap();
        arguments(input, &caller.principal, "base", limits).unwrap()
    };
    assert_eq!(prepare(br#"{"metadata":null}"#), prepare(b"{}"));
}

#[test]
fn delete_boundary() {
    let limits = ApiLimits {
        max_json_bytes: 2,
        max_event_bytes: 1,
        max_items: 1,
    };
    decode_claude_skill_write(b"{}", &limits).unwrap();
    let error = decode_claude_skill_write(b"{} ", &limits).unwrap_err();
    assert_eq!(
        error.into_response().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let invalid = decode_claude_skill_write(b"{", &limits).unwrap_err();
    assert_eq!(
        invalid.into_response().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[test]
fn replays_corpus() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/claude_skill_write");
    let count = read_dir(path)
        .unwrap()
        .inspect(|entry| {
            let seed = read(entry.as_ref().unwrap().path()).unwrap();
            let _decoded = decode_claude_skill_write(&seed, &ApiLimits::default());
        })
        .count();
    assert!(count >= 5);
}

#[rstest]
#[case::named("files", r#""param":"files""#)]
#[case::none("None", r#""param":null"#)]
#[tokio::test]
async fn provider_param(#[case] name: &str, #[case] expected: &str) {
    let mut failure = SkillCallError::field("anthropic", name);
    failure
        .headers
        .insert("retry-after".to_owned(), "5".to_owned());
    let response = WriteError::from(failure).into_response();
    assert_eq!(response.headers().get("retry-after").unwrap(), "5");
    let (status, text) = read_reply(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains(expected), "{text}");
    assert!(text.contains(r#""type":"invalid_request_error""#));
    assert!(text.contains(r#""code":"400""#));
}

#[rstest]
#[case::base("api_base", "override")]
#[case::key("api_key", "override")]
#[case::identity("user_id", "override")]
#[case::malformed_metadata("metadata", "override")]
#[case::non_object("metadata", "[]")]
#[case::text_null("metadata", "null")]
#[tokio::test]
async fn configured_destination(#[case] field: &str, #[case] value: &str) {
    let state = server(None, "");
    let app = hosted(&state, ALICE);
    let request = Request::post(HOSTED)
        .header("content-type", CONTENT)
        .body(Body::from(format!("{field}={value}")))
        .unwrap();
    let (status, text) = send(&app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains(field));
    assert!(!text.contains("override"));
    if field == "metadata" {
        assert!(text.contains(r#""type":"bad_request_error","param":"metadata","code":"400""#));
    }
}
