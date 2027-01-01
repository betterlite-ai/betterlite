#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderValue, StatusCode, header::CONTENT_TYPE};
use axum::routing::post as post_route;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::vertex_credential_sources::credential_source::MAX_CREDENTIALS_BYTES;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::auth_context::testing::master_caller;
use form_urlencoded::Serializer;
use rstest::rstest;
use tempfile::tempdir;

use super::{SEARCH, assert_error, finish, gateway, post, send, state_for};
use crate::api::batch_create_route::tests::{assert_issuer, vertex_account};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes::{Routes, handle};
use crate::api::vector_store_routes::{inline_account, validate_destination};

const RAG: &str = "vertex_ai/rag_api";
const DISCOVERY: &str = "vertex_ai/search_api";
const ALLOW: &str = "  allow_client_side_credentials: true\n";
const GRANT: &str = "model_list:\n  - model_name: grant-model\n    litellm_params:\n      model: openai/gpt-4o\n      configurable_clientside_auth_params: [vertex_ai_credentials]\n";
const QUERY: &str = r#"{"query":"notes"}"#;

fn defaults() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("VERTEXAI_PROJECT".to_owned(), "default-project".to_owned()),
        ("VERTEXAI_LOCATION".to_owned(), "us-east1".to_owned()),
        ("VERTEXAI_CREDENTIALS".to_owned(), vertex_account("default")),
    ])
}

fn store(provider: &str, registered: &str, named: &str) -> (Serving, String) {
    let result = if provider == DISCOVERY {
        r#"{"results":[{"chunk":{"id":"a","content":"answer","relevanceScore":0.75}}]}"#
    } else {
        r#"{"contexts":{"contexts":[{"text":"answer","sourceUri":"gs://docs/a","sourceDisplayName":"a","score":0.75}]}}"#
    };
    let answer = reply("200 OK", &[("content-type", "application/json")], result);
    let server = serve(answer, Duration::ZERO).unwrap();
    let address = server.address;
    let settings = format!(
        "credential_list:
  - credential_name: stored
    credential_info: {{}}
    credential_values: {{{named}}}
vector_store_registry:
  - vector_store_name: notes
    litellm_params:
      vector_store_id: vs_a
      custom_llm_provider: {provider}
      api_base: http://{address}/registered
      litellm_credential_name: stored
      {registered}
"
    );
    (server, settings)
}

async fn dispatched(server: Serving, identity: &str, corpus: Option<&str>) {
    let wire = finish(server).await.unwrap();
    assert_issuer(&wire.head, identity);
    assert!(!wire.body.contains("PRIVATE KEY"));
    if let Some(target) = corpus {
        assert_eq!(wire.line, "POST /registered:retrieveContexts HTTP/1.1");
        assert!(
            wire.body
                .contains(&format!("projects/{target}/ragCorpora/vs_a")),
            "{}",
            wire.body
        );
    } else {
        assert_eq!(wire.line, "POST /registered:search HTTP/1.1");
    }
}

#[rstest]
#[case::rag(RAG, Some("registered-project/locations/us-west1"))]
#[case::discovery(DISCOVERY, None)]
#[tokio::test]
async fn store_overrides_body(#[case] provider: &str, #[case] corpus: Option<&str>) {
    let registered = format!(
        "vertex_credentials: {}\n      vertex_project: registered-project",
        vertex_account("registered")
    );
    let named = format!(
        "vertex_credentials: '{}', vertex_project: named-project, vertex_location: us-west1",
        vertex_account("named")
    );
    let (server, settings) = store(provider, &registered, &named);
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let payload = format!(
        r#"{{"query":"notes","vertex_credentials":{}}}"#,
        vertex_account("caller")
    );
    let _answer = send(&app, post(SEARCH, &payload), StatusCode::OK).await;
    dispatched(server, "registered", corpus).await;
}

#[rstest]
#[case::canonical(RAG, "vertex", Some("named-project/locations/europe-west1"))]
#[case::alias(RAG, "vertex_ai", Some("named-project/locations/europe-west1"))]
#[case::discovery(DISCOVERY, "vertex_ai", None)]
#[tokio::test]
async fn named_fills_missing_fields(
    #[case] provider: &str,
    #[case] prefix: &str,
    #[case] corpus: Option<&str>,
) {
    let named = format!(
        "{prefix}_credentials: {}, {prefix}_project: named-project, {prefix}_location: europe-west1",
        vertex_account("named")
    );
    let (server, settings) = store(provider, "", &named);
    let app = gateway(&settings, defaults());
    let _answer = send(&app, post(SEARCH, QUERY), StatusCode::OK).await;
    dispatched(server, "named", corpus).await;
}

#[tokio::test]
async fn canonical_precedes_alias() {
    let named = format!(
        "vertex_credentials: '{}', vertex_project: preferred, vertex_location: us-west1",
        vertex_account("canonical")
    );
    let registered = format!(
        "vertex_ai_credentials: '{}'\n      vertex_ai_project: other\n      vertex_ai_location: europe-west1",
        vertex_account("alias")
    );
    let (server, settings) = store(RAG, &registered, &named);
    let app = gateway(&settings, defaults());
    let _answer = send(&app, post(SEARCH, QUERY), StatusCode::OK).await;
    dispatched(server, "canonical", Some("preferred/locations/us-west1")).await;
}

#[tokio::test]
async fn defaults_without_credentials() {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&settings, defaults());
    let _answer = send(&app, post(SEARCH, QUERY), StatusCode::OK).await;
    dispatched(
        server,
        "default",
        Some("default-project/locations/us-east1"),
    )
    .await;
}

#[tokio::test]
async fn trusted_path_still_works() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("account.json");
    fs::write(&path, vertex_account("file")).unwrap();
    let named = format!("vertex_ai_credentials: '{}'", path.display());
    let (server, settings) = store(DISCOVERY, "", &named);
    let app = gateway(&settings, defaults());
    let _answer = send(&app, post(SEARCH, QUERY), StatusCode::OK).await;
    dispatched(server, "file", None).await;
}

#[tokio::test]
async fn registry_credentials_win_last() {
    let named = format!(
        "vertex_credentials: '{}', vertex_project: final-project",
        vertex_account("last")
    );
    let registered = format!(
        "vertex_credentials: '{}'\n      vertex_project: registered",
        vertex_account("registered")
    );
    let (server, settings) = store(RAG, &registered, &named);
    let config = ConfigLoader { lookup: defaults() }.load(&settings).unwrap();
    let mut routes = Routes::new(state_for(&config), ProcessorSettings::default());
    let stores = routes.stores.as_mut().unwrap();
    stores
        .registry
        .stores
        .first_mut()
        .unwrap()
        .litellm_credential_name = Some("stored".to_owned());
    let app = Router::new()
        .route(SEARCH, post_route(handle))
        .with_state(Arc::new(routes));
    let mut request = post(SEARCH, QUERY);
    request.extensions_mut().insert(master_caller());
    let _answer = send(&app, request, StatusCode::OK).await;
    dispatched(server, "last", Some("final-project/locations/us-east1")).await;
}

#[rstest]
#[case::object(
    RAG,
    "vertex_credentials",
    ALLOW,
    Some("default-project/locations/us-east1")
)]
#[case::text(DISCOVERY, "vertex_ai_credentials", ALLOW, None)]
#[case::model_grant(DISCOVERY, "vertex_ai_credentials", GRANT, None)]
#[tokio::test]
async fn permitted_caller_wins(
    #[case] provider: &str,
    #[case] field: &str,
    #[case] opt_in: &str,
    #[case] corpus: Option<&str>,
) {
    let named = format!("{field}: '{}'", vertex_account("named"));
    let (server, settings) = store(provider, "", &named);
    let app = gateway(&format!("{opt_in}{settings}"), defaults());
    let account = vertex_account("caller");
    let value = if provider == DISCOVERY {
        serde_json::to_string(&account).unwrap()
    } else {
        account
    };
    let model = if opt_in == GRANT {
        r#","model":"grant-model","api_key":"sk-caller""#
    } else {
        ""
    };
    let body = format!(r#"{{"query":"notes","{field}":{value}{model}}}"#);
    let _answer = send(&app, post(SEARCH, &body), StatusCode::OK).await;
    dispatched(server, "caller", corpus).await;
}

#[rstest]
#[case::canonical("", r#""vertex_credentials":"path""#, "vertex_credentials")]
#[case::alias("", r#""vertex_ai_credentials":"path""#, "vertex_ai_credentials")]
#[case::key(
    "",
    r#""api_key":"sk-caller","vertex_credentials":"path""#,
    "vertex_credentials"
)]
#[case::nested(
    "",
    r#""extra_body":{"vertex_ai_credentials":"path"}"#,
    "vertex_ai_credentials"
)]
#[case::wrong_model(
    GRANT,
    r#""model":"other","vertex_ai_credentials":"path""#,
    "vertex_ai_credentials"
)]
#[case::wrong_name(
    GRANT,
    r#""model":"grant-model","vertex_credentials":"path""#,
    "vertex_credentials"
)]
#[tokio::test]
async fn exact_grant_required(#[case] policy: &str, #[case] fields: &str, #[case] banned: &str) {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&format!("{policy}{settings}"), defaults());
    let body = format!(r#"{{"query":"notes",{fields}}}"#);
    let (_, error) = send(&app, post(SEARCH, &body), StatusCode::UNAUTHORIZED).await;
    assert_error(&error, "auth_error", "401", &JsonValue::from("None"));
    assert!(error.to_string().contains(banned));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

async fn invalid_input(field: &str, value: &str) {
    let registered = format!("vertex_credentials: '{}'", vertex_account("registered"));
    let (server, settings) = store(RAG, &registered, "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let payload = format!(r#"{{"query":"notes","{field}":{value}}}"#);
    let (_, error) = send(&app, post(SEARCH, &payload), StatusCode::BAD_REQUEST).await;
    let message = error.to_string();
    assert!(message.contains(field), "{message}");
    assert!(!message.contains("secret"));
    assert!(!message.contains("PRIVATE KEY"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::path("vertex_credentials", r#""/secret/credentials.json""#)]
#[case::reference("vertex_ai_credentials", r#""os.environ/secret""#)]
#[case::malformed("vertex_credentials", r#""{secret""#)]
#[case::invalid_type("vertex_credentials", "false")]
#[case::missing_key(
    "vertex_ai_credentials",
    r#"{"type":"service_account","client_email":"secret"}"#
)]
#[case::external("vertex_ai_credentials", r#"{"type":"external_account","audience":"a","subject_token_type":"token","token_url":"https://secret","credential_source":{"file":"secret"}}"#)]
#[case::user(
    "vertex_credentials",
    r#"{"type":"authorized_user","client_id":"a","client_secret":"b","refresh_token":"secret"}"#
)]
#[case::impersonated("vertex_credentials", r#"{"type":"impersonated_service_account"}"#)]
#[case::named("litellm_credential_name", r#""stored""#)]
#[case::project("vertex_project", r#""project""#)]
#[case::region("vertex_ai_location", r#""us-west1""#)]
#[case::array("vertex_ai_credentials", r#"["secret.json"]"#)]
#[case::number("vertex_credentials", "0.25")]
#[tokio::test]
async fn rejects_before_store_overlay(#[case] field: &str, #[case] value: &str) {
    invalid_input(field, value).await;
}

#[rstest]
#[case::unknown("type", "other")]
#[case::endpoint("token_uri", "https://secret/token")]
#[case::universe("universe_domain", "secret")]
#[case::auth("auth_uri", "https://secret")]
#[case::cert("auth_provider_x509_cert_url", "https://secret")]
#[case::client_cert("client_x509_cert_url", "https://secret")]
#[case::file("file", "secret")]
#[case::key("private_key", "secret")]
#[case::invalid_der(
    "private_key",
    "-----BEGIN PRIVATE KEY-----\nYWJj\n-----END PRIVATE KEY-----\n"
)]
#[case::email("client_email", "")]
#[tokio::test]
async fn rejects_modified_accounts(#[case] field: &str, #[case] value: &str) {
    let mut document = serde_json::from_str::<JsonValue>(&vertex_account("caller")).unwrap();
    document[field] = JsonValue::from(value);
    invalid_input("vertex_ai_credentials", &document.to_string()).await;
}

#[tokio::test]
async fn unsafe_alias_cannot_hide() {
    let (server, settings) = store(DISCOVERY, "", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let account = vertex_account("valid");
    let mut alias = serde_json::from_str::<JsonValue>(&account).unwrap();
    alias["universe_domain"] = JsonValue::from("secret.example");
    let payload = format!(
        r#"{{"query":"notes","vertex_credentials":{account},"vertex_ai_credentials":{alias}}}"#
    );
    let (_, error) = send(&app, post(SEARCH, &payload), StatusCode::BAD_REQUEST).await;
    assert_eq!(
        error["detail"],
        "vertex_ai_credentials is reserved for server configuration"
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[test]
fn standard_account_at_limit() {
    let mut document = serde_json::from_str::<JsonValue>(&vertex_account("caller")).unwrap();
    document["token_uri"] = JsonValue::from("https://oauth2.googleapis.com/token");
    document["auth_uri"] = JsonValue::from("https://accounts.google.com/o/oauth2/auth");
    document["auth_provider_x509_cert_url"] =
        JsonValue::from("https://www.googleapis.com/oauth2/v1/certs");
    document["client_x509_cert_url"] =
        JsonValue::from("https://www.googleapis.com/robot/v1/metadata/x509/caller%40example.com");
    document["universe_domain"] = JsonValue::from("googleapis.com");
    document["client_id"] = JsonValue::from("123");
    let mut text = document.to_string();
    let padding = MAX_CREDENTIALS_BYTES.checked_sub(text.len()).unwrap();
    text.push_str(&" ".repeat(padding));
    let mut fields =
        serde_json::from_str(&format!(r#"{{"vertex_credentials":{document}}}"#)).unwrap();
    validate_destination(&fields).unwrap();
    fields.insert(
        "vertex_ai_credentials".to_owned(),
        JsonValue::from(text.clone()),
    );
    validate_destination(&fields).unwrap();
    text.push(' ');
    fields.insert("vertex_ai_credentials".to_owned(), JsonValue::from(text));
    let response = validate_destination(&fields).unwrap_err();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn unknown_named_field_rejected() {
    let (server, settings) = store(DISCOVERY, "", "vertex_unknown: secret");
    let app = gateway(&settings, defaults());
    let (_, error) = send(&app, post(SEARCH, QUERY), StatusCode::BAD_REQUEST).await;
    assert!(error.to_string().contains("vertex_unknown"));
    assert!(!error.to_string().contains("secret"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::missing_boundary("query=notes")]
#[case::non_object("[]")]
#[tokio::test]
async fn malformed_vector_form(#[case] body: &str) {
    let (server, settings) = store(RAG, "vertex_credentials: missing-server-account.json", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let mut request = post(SEARCH, body);
    request.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("multipart/form-data"),
    );
    let (_, error) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert_error(
        &error,
        "invalid_request_error",
        "400",
        &JsonValue::from("request_body"),
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn form_cannot_bypass_opt_in() {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&settings, defaults());
    let account = vertex_account("unapproved");
    let body = format!(r#"{{"query":"notes","vertex_credentials":{account}}}"#);
    let mut request = post(SEARCH, &body);
    request.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("multipart/form-data; boundary=missing"),
    );
    let (_, error) = send(&app, request, StatusCode::UNAUTHORIZED).await;
    assert!(error.to_string().contains("vertex_credentials"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::rag(RAG, r#""extra_body":{"vertex_ai_credentials":"secret.json"}"#)]
#[case::discovery(DISCOVERY, r#""extra_body":{"vertex_ai_credentials":"secret.json"}"#)]
#[case::metadata(RAG, r#""metadata":"{\"vertex_ai_credentials\":\"secret.json\"}""#)]
#[case::nested(
    DISCOVERY,
    r#""litellm_params":{"metadata":{"vertex_ai_credentials":false}}"#
)]
#[case::fallback(
    RAG,
    r#""fallbacks":[{"model":"other","vertex_ai_credentials":"secret"}]"#
)]
#[case::tree(RAG, r#""metadata[vertex_ai_credentials][file]":"secret""#)]
#[case::brackets(DISCOVERY, r#""litellm_metadata[vertex_ai_credentials]":"secret""#)]
#[case::both(
    DISCOVERY,
    &format!(
        r#""extra_body":{{"vertex_credentials":{},"vertex_ai_credentials":"secret.json"}}"#,
        vertex_account("valid")
    )
)]
#[case::normalized(RAG, r#""metadata[vertex_ai_credentials]]":"secret.json""#)]
#[case::group_target(
    DISCOVERY,
    r#""fallbacks":[{"vertex_credentials":[{"model":"backup","vertex_ai_credentials":"secret.json"}]}]"#
)]
#[case::override_target(
    RAG,
    r#""router_settings_override":{"content_policy_fallbacks":[{"vertex_ai_credentials":"secret.json"}]}"#
)]
#[case::nested_target(
    RAG,
    r#""fallbacks":[{"model":"backup","context_window_fallbacks":[{"vertex_ai_credentials":"secret.json"}]}]"#
)]
#[case::nested_array(DISCOVERY, r#""extra_body":{"vertex_ai_credentials":["secret.json"]}"#)]
#[tokio::test]
async fn nested_source_is_rejected(#[case] provider: &str, #[case] fields: &str) {
    let (server, settings) = store(provider, "", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let body = format!(r#"{{"query":"notes",{fields}}}"#);
    let (_, error) = send(&app, post(SEARCH, &body), StatusCode::BAD_REQUEST).await;
    assert!(error.to_string().contains("vertex_ai_credentials"));
    assert!(!error.to_string().contains("secret"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::group(r#""fallbacks":[{"vertex_credentials":["backup"]}]"#)]
#[case::settings(r#""router_settings_override":{"vertex_ai_credentials":"ignored"}"#)]
#[case::model(r#""fallbacks":[{"model":"backup","data":[{"vertex_credentials":"ignored"}]}]"#)]
#[tokio::test]
async fn only_fallback_targets_count(#[case] fields: &str) {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&settings, defaults());
    let body = format!(r#"{{"query":"notes",{fields}}}"#);
    let _answer = send(&app, post(SEARCH, &body), StatusCode::OK).await;
    dispatched(
        server,
        "default",
        Some("default-project/locations/us-east1"),
    )
    .await;
}

#[rstest]
#[case::path("vertex_credentials")]
#[case::alias("vertex_ai_credentials")]
#[case::brackets("metadata[vertex_ai_credentials]]")]
#[tokio::test]
async fn unsafe_form_is_rejected(#[case] field: &str) {
    let (server, settings) = store(RAG, "vertex_credentials: missing-server-account.json", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let mut request = post(SEARCH, &format!("query=notes&{field}=bad.json"));
    request.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let (_, error) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(
        error
            .to_string()
            .contains(field.trim_start_matches("metadata[").trim_end_matches(']'))
    );
    assert!(!error.to_string().contains("bad.json"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::canonical("metadata[vertex_credentials]")]
#[case::alias("litellm_metadata[vertex_ai_credentials]")]
#[tokio::test]
async fn bracketed_inline_account(#[case] prefix: &str) {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let fields =
        serde_json::from_str::<BTreeMap<String, String>>(&vertex_account("nested")).unwrap();
    let pairs = fields
        .into_iter()
        .map(|(key, value)| (format!("{prefix}[{key}]"), value));
    let body = Serializer::new(String::new())
        .append_pair("query", "notes")
        .extend_pairs(pairs)
        .finish();
    let mut request = post(SEARCH, &body);
    request.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let _answer = send(&app, request, StatusCode::OK).await;
    dispatched(
        server,
        "default",
        Some("default-project/locations/us-east1"),
    )
    .await;
}

#[tokio::test]
async fn checked_form_reaches_search() {
    let (server, settings) = store(DISCOVERY, "", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let body = Serializer::new(String::new())
        .append_pair("query", "form notes")
        .append_pair("vertex_credentials", &vertex_account("form"))
        .finish();
    let mut request = post(SEARCH, &body);
    request.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let _answer = send(&app, request, StatusCode::OK).await;
    let wire = finish(server).await.unwrap();
    assert_issuer(&wire.head, "form");
    assert!(wire.body.contains("form notes"));
    assert!(!wire.body.contains("PRIVATE KEY"));
}

#[rstest]
#[case::create("/v1/vector_stores", "vertex_credentials")]
#[case::update("/v1/vector_stores/vs_a", "vertex_ai_credentials")]
#[tokio::test]
async fn writes_refuse_caller_accounts(#[case] path: &str, #[case] field: &str) {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let account = vertex_account("writer");
    let body =
        format!(r#"{{"name":"notes","custom_llm_provider":"vertex_ai","{field}":{account}}}"#);
    let (_, error) = send(&app, post(path, &body), StatusCode::BAD_REQUEST).await;
    assert!(error.to_string().contains(field));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
fn replays_the_vertex_account_corpus(#[files("fuzz/corpus/vertex_account/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    assert_eq!(inline_account(&bytes), path.ends_with("valid.json"));
}

#[tokio::test]
async fn nested_inline_is_checked() {
    let (server, settings) = store(RAG, "", "");
    let app = gateway(&format!("{ALLOW}{settings}"), defaults());
    let account = vertex_account("nested");
    let payload = format!(r#"{{"query":"notes","metadata":{{"vertex_credentials":{account}}}}}"#);
    let _answer = send(&app, post(SEARCH, &payload), StatusCode::OK).await;
    dispatched(
        server,
        "default",
        Some("default-project/locations/us-east1"),
    )
    .await;
}
