#![cfg(test)]

use std::collections::BTreeMap;
use std::fs::{read, read_dir};
use std::path::PathBuf;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse as _;
use axum::{Extension, Router};
use betterlite_anthropic::skills::wire::{ListSkillsResponse, Skill};
use betterlite_config::loader::{ConfigLoader, EnvironmentLookup as _};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::schema_identity_history::SCHEMA_UPDATE;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use clap::Parser;
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{
    Field, ReadEnvironment, SkillSearch, caller_metadata, decode_claude_skill_read,
    mount as mount_reads, query::Parameters, resolve,
};
use crate::app::inference::skill_calls::pipeline::SkillProcessor;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use serde_json::Number;

const LIST: &str = "/v1/skills";
const GET: &str = "/v1/skills/single";
const LOCAL: &str = "/v1/skills?custom_llm_provider=litellm_proxy";
const ALICE: &str = r#"{"user_id":"alice"}"#;
const TEAM: &str = r#"{"user_id":"sam","team_id":"blue"}"#;
const MASTER: &str = "Bearer sk-read-master";
const SKILL: &str = r#"{"id":"single","created_at":"then","updated_at":"now","source":"custom"}"#;
const PAGE: &str = r#"{"data":[],"has_more":true,"next_page":"next"}"#;
const SEED: &str = r#"
INSERT INTO "LiteLLM_SkillsTable" (skill_id,created_by,created_at,instructions) VALUES
('foreign','bob','2025-01-07','private'),
('group','team:blue','2025-01-06','shared'),
('single','alice','2025-01-05','internal'),
('prefixed','user:alice','2025-01-04','internal'),
('org','org:acme','2025-01-03','internal'),
('key','key:hashed-key','2025-01-02','internal'),
('unknown',NULL,'2025-01-01','internal')
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn server(settings: &str, database: Option<&PostgresFixture>) -> Arc<ServerState> {
    let lookup = BTreeMap::from([("ANTHROPIC_API_KEY".to_owned(), "configured".to_owned())]);
    // route_request answers a skill call without a model only while a router is installed
    let models = if settings.contains("model_list") {
        ""
    } else {
        "model_list: [{model_name: unused, litellm_params: {model: openai/gpt-4o, api_key: sk-unused}}]\n"
    };
    let mut config = ConfigLoader { lookup }
        .load(&format!(
            "{models}general_settings: {{master_key: sk-read-master}}\n{settings}"
        ))
        .unwrap();
    config.sections.database_urls.config_url = database.map(|db| db.options.url.clone());
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    state
        .shared
        .router
        .install_from_config(&state.config, false, construction)
        .unwrap();
    state
}

fn mount(state: &Arc<ServerState>, limits: ApiLimits) -> Router {
    mount_reads(
        state,
        limits,
        SkillProcessor::new(state),
        SkillSearch::new(state),
    )
}

async fn database(settings: &str) -> (PostgresFixture, Router) {
    let url = Environment::parse_from(["read"])
        .url
        .map(SecretString::from);
    let statements = vec![
        from_utf8(SCHEMA_UPDATE.bytes).unwrap().to_owned(),
        SEED.to_owned(),
    ];
    let mut task = PostgresFixture::provision_with_statements(url.as_ref(), statements);
    let fixture = task.resolve().await.unwrap();
    let state = server(settings, Some(&fixture));
    let app = mount(&state, ApiLimits::default());
    (fixture, app)
}

async fn send(app: &Router, path: &str, body: &str, auth: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::get(path).header("content-type", "application/json");
    if let Some(key) = auth {
        builder = builder.header("authorization", key);
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn page(app: &Router, path: &str, body: &str) -> ListSkillsResponse {
    let (status, text) = send(app, path, body, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.contains("instructions"));
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn skill_list_grants() {
    let (fixture, app) = database("").await;
    let caller = caller_through_key_stage(
        r#"{"user_id":"alice","org_id":"acme","object_permission":{"object_permission_id":"plugins","skills":["foreign"]}}"#,
    );
    let scoped = app.clone().layer(Extension(caller));
    let forged = r#"{"metadata":{"user_api_key_auth":{"user_id":"bob"}},"litellm_metadata":{"user_api_key_auth":{"user_role":"proxy_admin"}}}"#;
    let allowed = page(&scoped, LOCAL, forged).await;
    let ids: Vec<_> = allowed.data.iter().map(|skill| skill.id.as_str()).collect();
    assert_eq!(ids, ["single", "prefixed", "org", "key"]);
    assert!(!allowed.has_more);
    let admin = app.layer(Extension(master_caller()));
    assert_eq!(page(&admin, LOCAL, "").await.data.len(), 7);
    drop((scoped, admin));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn skill_team_visibility() {
    let (fixture, app) = database("").await;
    let active = app.clone().layer(Extension(caller_through_key_stage(TEAM)));
    let listing = page(&active, LOCAL, "").await;
    let ids: Vec<_> = listing.data.iter().map(|skill| skill.id.as_str()).collect();
    assert_eq!(ids, ["group", "key"]);
    let key = caller_through_key_stage(TEAM)
        .principal
        .source_key
        .0
        .unwrap();
    let internal = app.layer(Extension(key));
    let path = "/v1/skills/group?custom_llm_provider=anthropic&query=&top_k=0&limit=bad";
    let body = r#"{"skill_id":"foreign","custom_llm_provider":"litellm_proxy"}"#;
    let (status, text) = send(&internal, path, body, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let skill: Skill = serde_json::from_str(&text).unwrap();
    assert_eq!(skill.id, "group");
    assert_eq!(skill.source, "custom");
    assert_eq!(skill.created_at, "2025-01-06T00:00:00+00:00");
    assert!(skill.updated_at.ends_with("+00:00"));
    assert!(!text.contains("shared"));
    drop((active, internal));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn skill_get_denied() {
    let (fixture, app) = database("").await;
    let single = "/v1/skills/single?custom_llm_provider=litellm_proxy";
    let owner = app
        .clone()
        .layer(Extension(caller_through_key_stage(ALICE)));
    assert_eq!(send(&owner, single, "", None).await.0, StatusCode::OK);
    let outsider = app.layer(Extension(caller_through_key_stage(TEAM)));
    let body = r#"{"metadata":{"user_api_key_auth":{"user_id":"alice"}}}"#;
    let (status, text) = send(&outsider, single, body, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    assert!(
        text.contains(r#""type":"internal_server_error","param":null,"code":"500""#),
        "{text}"
    );
    assert!(!text.contains("instructions"));
    let missing = "/v1/skills/absent?custom_llm_provider=litellm_proxy";
    let (not_found, failure) = send(&outsider, missing, "", None).await;
    assert_eq!(not_found, status);
    assert!(failure.contains(r#""type":"internal_server_error","param":null,"code":"500""#));
    drop((owner, outsider));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn skill_pagination() {
    let (fixture, app) = database("").await;
    let user = app.layer(Extension(caller_through_key_stage(ALICE)));
    let path = format!("{LOCAL}&limit=1&after_id=single&before_id=key");
    let first = page(&user, &path, "").await;
    assert_eq!(first.data.len(), 1);
    assert_eq!(first.data.first().unwrap().id, "single");
    assert!(first.has_more);
    assert_eq!(first.next_page, None);
    let overridden = page(
        &user,
        &path,
        r#"{"limit":2,"page":"unused","source":"anthropic"}"#,
    )
    .await;
    assert_eq!(overridden.data.len(), 2);
    assert_eq!(overridden.data.last().unwrap().id, "prefixed");
    assert!(overridden.has_more);
    assert_eq!(
        overridden.data.last().unwrap().created_at,
        "2025-01-04T00:00:00+00:00"
    );
    drop(user);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::unsupported("/v1/skills?query=x", "skill_search_unsupported_provider")]
#[case::no_model(
    "/v1/skills?query=rank+me&top_k=100&custom_llm_provider=litellm_proxy",
    "skill_search_not_configured"
)]
#[tokio::test]
async fn skill_list_search(#[case] path: &str, #[case] error: &str) {
    let (fixture, app) = database("").await;
    let user = app.layer(Extension(caller_through_key_stage(ALICE)));
    let (status, text) = send(&user, path, "{", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(
        text.starts_with(&format!(r#"{{"detail":{{"error":"{error}","message":""#)),
        "{text}"
    );
    drop(user);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn scoped_search() {
    let settings = "litellm_settings: {skill_search_embedding_model: rank}\nmodel_list: [{model_name: rank, litellm_params: {model: openai/text-embedding-3-small, api_key: sk-test}}]";
    let (fixture, app) = database(settings).await;
    let key = caller_through_key_stage(r#"{"user_id":"nobody"}"#)
        .principal
        .source_key
        .0
        .unwrap();
    let user = app.layer(Extension(key));
    let path = format!("{LOCAL}&query=x&top_k=1");
    let result = page(&user, &path, r#"{"custom_llm_provider":"anthropic"}"#).await;
    assert!(result.data.is_empty());
    assert_eq!(result.next_page, None);
    assert!(!result.has_more);
    drop(user);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::list(LIST, "", PAGE, "/v1/skills?limit=10", r#""next_page":"next""#)]
#[case::with_source(
    "/v1/skills?limit=5&after_id=a&before_id=b",
    r#"{"limit":3,"page":"two","source":"custom"}"#,
    PAGE,
    "/v1/skills?limit=3&page=two&source=custom",
    r#""has_more":true"#
)]
#[case::single(
    GET,
    r#"{"skill_id":"other","extra_headers":{"x-extra":"value"}}"#,
    SKILL,
    GET,
    r#""id":"single""#
)]
#[tokio::test]
async fn route_aliases(
    #[case] path: &str,
    #[case] body: &str,
    #[case] answer: &str,
    #[case] target: &str,
    #[case] expected: &str,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], answer),
        Duration::ZERO,
    )
    .unwrap();
    let settings = format!(
        "environment_variables: {{ANTHROPIC_API_BASE: 'http://{}'}}",
        upstream.address
    );
    let app = router(server(&settings, None), Router::new(), Router::new());
    let (status, text) = send(&app, path, body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains(expected), "{text}");
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with(&format!("GET {target} ")),
        "{}",
        sent.line
    );
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("x-api-key: configured"));
    assert!(headers.contains("anthropic-beta:"));
    if path == GET {
        assert!(headers.contains("x-extra: value"));
        let skill: Skill = serde_json::from_str(&text).unwrap();
        assert_eq!(skill.created_at, "then");
        assert_eq!(skill.updated_at, "now");
    }
}

#[rstest]
#[case::list(LIST)]
#[case::get(GET)]
#[tokio::test]
async fn provider_error(#[case] path: &str) {
    let upstream = serve(
        reply(
            "404 Not Found",
            &[("content-type", "application/json")],
            r#"{"error":"missing skill"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let settings = format!(
        "environment_variables: {{ANTHROPIC_BASE_URL: 'http://{}'}}",
        upstream.address
    );
    let app =
        mount(&server(&settings, None), ApiLimits::default()).layer(Extension(master_caller()));
    let (status, text) = send(&app, path, "", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    assert!(
        text.contains(r#""type":"invalid_request_error","param":null,"code":"404""#),
        "{text}"
    );
    upstream.finish().unwrap();
}

#[rstest]
#[case::list(LIST)]
#[case::get(GET)]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    let app = router(server("", None), Router::new(), Router::new());
    let (status, text) = send(&app, path, "", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        text.contains(r#""type":"auth_error","param":"None","code":"401""#),
        "{text}"
    );
}

#[rstest]
#[case::list(LIST)]
#[case::get(GET)]
#[tokio::test]
async fn auth_invalid(#[case] path: &str) {
    let app = router(server("", None), Router::new(), Router::new());
    let (status, text) = send(&app, path, "", Some("Bearer sk-invalid")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        text.contains(r#""type":"no_db_connection","param":null,"code":"400""#),
        "{text}"
    );
}

#[tokio::test]
async fn missing_principal() {
    let app = mount(&server("", None), ApiLimits::default());
    let (status, _) = send(&app, LOCAL, "", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::all("limit=xx&query=&top_k=0",r#"{"detail":[{"type":"int_parsing","loc":["query","limit"],"msg":"Input should be a valid integer, unable to parse string as an integer"},{"type":"string_too_short","loc":["query","query"],"msg":"String should have at least 1 character"},{"type":"greater_than_equal","loc":["query","top_k"],"msg":"Input should be greater than or equal to 1"}]}"#)]
#[case::upper("top_k=101",r#"{"detail":[{"type":"less_than_equal","loc":["query","top_k"],"msg":"Input should be less than or equal to 100"}]}"#)]
#[case::overflow("top_k=99999999999999999999",r#"{"detail":[{"type":"less_than_equal","loc":["query","top_k"],"msg":"Input should be less than or equal to 100"}]}"#)]
#[case::underflow("top_k=-99999999999999999999",r#"{"detail":[{"type":"greater_than_equal","loc":["query","top_k"],"msg":"Input should be greater than or equal to 1"}]}"#)]
#[case::integer("top_k=1.5",r#"{"detail":[{"type":"int_parsing","loc":["query","top_k"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#)]
#[tokio::test]
async fn query_errors(#[case] params: &str, #[case] expected: &str) {
    let app = mount(&server("", None), ApiLimits::default()).layer(Extension(master_caller()));
    let path = format!("{LIST}?{params}");
    let (status, text) = send(&app, &path, r#"{"limit":1}"#, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text, expected);
}

#[rstest]
#[case::default("query=one+two", 5)]
#[case::first("query=one+two&top_k=1", 1)]
#[case::decimal("query=one+two&top_k=2.0", 2)]
#[case::last("query=&query=one%20two&top_k=0&top_k=100", 100)]
fn search_limits(#[case] params: &str, #[case] expected: usize) {
    let listing = Parameters::decode(params).listing().unwrap();
    assert_eq!(listing.query.as_deref(), Some("one two"));
    assert_eq!(listing.top_k, expected);
}

#[rstest]
#[case::absent("", "", None, None)]
#[case::header("{}", "", Some("header"), Some("header"))]
#[case::url(
    r#"{"model":null}"#,
    "model=first&model=url",
    Some("header"),
    Some("url")
)]
#[case::body(r#"{"model":"body"}"#, "model=url", Some("header"), Some("body"))]
#[case::empty(r#"{"model":""}"#, "model=url", None, Some(""))]
fn model_selection(
    #[case] body: &str,
    #[case] params: &str,
    #[case] header: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut input = decode_claude_skill_read(body.as_bytes(), &ApiLimits::default()).unwrap();
    let mut builder = Request::get(LIST);
    if let Some(model) = header {
        builder = builder.header("x-litellm-model", model);
    }
    let request = builder.body(()).unwrap();
    resolve(
        &mut input,
        Parameters::decode(params).routing,
        request.headers(),
    );
    assert_eq!(input.call.routing.model.as_deref(), expected);
    assert_eq!(
        input.call.routing.custom_llm_provider.as_deref(),
        Some("anthropic")
    );
}

#[rstest]
#[case::query("{}", 7, "first", "last")]
#[case::body(r#"{"limit":0,"after_id":"","before_id":"body"}"#, 0, "", "body")]
#[case::nulls(
    r#"{"limit":null,"after_id":null,"before_id":null}"#,
    7,
    "first",
    "last"
)]
fn list_arguments(
    #[case] body: &str,
    #[case] limit: i64,
    #[case] after: &str,
    #[case] before: &str,
) {
    let input = decode_claude_skill_read(body.as_bytes(), &ApiLimits::default()).unwrap();
    let listing = Parameters::decode("limit=1&limit=7&after_id=first&before_id=last")
        .listing()
        .unwrap();
    let fields = input.list(listing.page).fields;
    assert_eq!(
        fields.get("limit"),
        Some(&Field::Number(Number::from(limit)))
    );
    assert_eq!(fields.get("after_id"), Some(&Field::Text(after.to_owned())));
    assert_eq!(
        fields.get("before_id"),
        Some(&Field::Text(before.to_owned()))
    );
}

#[rstest]
#[case::provider("api_base")]
#[case::key("api_key")]
#[case::identity("user_id")]
#[case::metadata("metadata")]
#[tokio::test]
async fn rejects_overrides(#[case] field: &str) {
    let app = mount(&server("", None), ApiLimits::default()).layer(Extension(master_caller()));
    let body = format!(r#"{{"{field}":"forged"}}"#);
    let (status, text) = send(&app, LOCAL, &body, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains(field));
    assert!(!text.contains("forged"));
}

#[tokio::test]
async fn body_boundary() {
    let limits = ApiLimits {
        max_json_bytes: 2,
        max_event_bytes: 1,
        max_items: 1,
    };
    decode_claude_skill_read(b"{}", &limits).unwrap();
    let error = decode_claude_skill_read(b"{} ", &limits).unwrap_err();
    assert_eq!(
        error.into_response().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let app = mount(&server("", None), limits).layer(Extension(master_caller()));
    assert_eq!(
        send(&app, GET, "{} ", None).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        send(&app, LIST, "{", None).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[test]
fn replays_corpus() {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/claude_skill_read");
    let replayed = read_dir(directory).unwrap().fold(0_usize, |count, file| {
        let bytes = read(file.unwrap().path()).unwrap();
        let _result = decode_claude_skill_read(&bytes, &ApiLimits::default());
        count.saturating_add(1)
    });
    assert!(replayed >= 5);
}

#[tokio::test]
async fn read_environment() {
    let state = server(
        "environment_variables: {ANTHROPIC_API_BASE: https://example.test}",
        None,
    );
    let lookup = ReadEnvironment(&state);
    assert_eq!(
        lookup.lookup("ANTHROPIC_API_BASE").as_deref(),
        Some("https://example.test")
    );
    assert_eq!(lookup.lookup("ANTHROPIC_BASE_URL"), None);
}

#[test]
fn metadata_scope() {
    let auth = caller_through_key_stage(ALICE);
    let limits = ApiLimits::default();
    let prepare = |raw| caller_metadata(&auth.principal, raw, limits).unwrap();
    assert_eq!(prepare(None), prepare(Some(Field::Null)));
    let fields = serde_json::from_str(
        r#"{"tag":"daily","user_api_key_user_id":"bob","user_api_key_auth":{}}"#,
    )
    .unwrap();
    let Field::Object(metadata) = prepare(Some(fields)) else {
        panic!("missing trusted metadata");
    };
    let expected: Field = serde_json::from_str(r#"{"tag":"daily"}"#).unwrap();
    assert_eq!(metadata.get("requester_metadata"), Some(&expected));
    let identity: Field =
        serde_json::from_value(serde_json::to_value(&auth.principal).unwrap()).unwrap();
    assert_eq!(metadata.get("user_api_key_auth"), Some(&identity));
}

#[rstest]
#[case::model("model")]
#[case::provider("custom_llm_provider")]
#[case::limit("limit")]
#[case::cursor("before_id")]
#[tokio::test]
async fn wrong_field_type(#[case] name: &str) {
    let app = mount(&server("", None), ApiLimits::default()).layer(Extension(master_caller()));
    let body = format!(r#"{{"{name}":["rejected-value"]}}"#);
    let (status, text) = send(&app, LOCAL, &body, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains(name), "{text}");
    assert!(!text.contains("rejected-value"));
}

#[test]
fn trailing_json() {
    let error = decode_claude_skill_read(b"{} {}", &ApiLimits::default()).unwrap_err();
    assert_eq!(
        error.into_response().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}
