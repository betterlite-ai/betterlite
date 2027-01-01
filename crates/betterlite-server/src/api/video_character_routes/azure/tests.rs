#![cfg(test)]

use crate::api::video_character_routes::{sdk::Arguments, transport::Provider};
use crate::app::inference::video_runtime::tests::video_router;
use crate::routes::tests::{empty_config, executor_and_shared, router, state_for};
use crate::state::ServerState;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::video_character_transport::config::{
    CharacterConfig as _, CharacterEnvironment,
};
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_http::interactions::base::{Params, RequestHeaders};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

#[rstest]
#[case::principal(Some("tenant"), Some("secret"), None, None, true)]
#[case::password(None, None, Some("user"), Some("pass"), true)]
#[case::no_tenant(None, Some("secret"), None, None, false)]
#[case::no_secret(Some("tenant"), None, None, None, false)]
#[case::no_password(None, None, Some("user"), None, false)]
#[case::no_user(None, None, None, Some("pass"), false)]
fn entra_sources(
    #[case] tenant: Option<&str>,
    #[case] secret: Option<&str>,
    #[case] user: Option<&str>,
    #[case] password: Option<&str>,
    #[case] enabled: bool,
) {
    let params = EntraParams {
        azure_ad_token: None,
        tenant_id: tenant.map(str::to_owned),
        client_id: Some("app".to_owned()),
        client_secret: secret.map(SecretString::from),
        azure_scope: Some("scope".to_owned()),
        azure_username: user.map(str::to_owned),
        azure_password: password.map(SecretString::from),
    };
    let mut credentials = params.deployment_settings(&BTreeMap::new());
    let environment = super::variables(&credentials, &BTreeMap::new());
    assert_eq!(environment["AZURE_CLIENT_ID"], "app");
    assert_eq!(environment["AZURE_SCOPE"], "scope");
    assert_eq!(
        environment.get("AZURE_TENANT_ID").map(String::as_str),
        tenant
    );
    assert_eq!(
        environment.get("AZURE_CLIENT_SECRET").map(String::as_str),
        secret
    );
    assert_eq!(environment.get("AZURE_USERNAME").map(String::as_str), user);
    assert_eq!(
        environment.get("AZURE_PASSWORD").map(String::as_str),
        password
    );
    assert_eq!(
        super::provider(&credentials, &environment).is_some(),
        enabled
    );
    credentials.client_id = None;
    assert!(super::provider(&credentials, &environment).is_none());
}

fn with_manager(config: &Config) -> (ServerState, Arc<RecordingReader>) {
    let startup = BTreeMap::from([
        ("AZURE_AD_TOKEN".to_owned(), "stale-token".to_owned()),
        ("AZURE_API_KEY".to_owned(), "stale-key".to_owned()),
    ]);
    let (executor, mut shared) = executor_and_shared(config, startup, None);
    let reader = Arc::new(RecordingReader::default());
    shared.live_secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let server = ServerState::new(config, Arc::new(executor), Arc::new(shared));
    (server, reader)
}

async fn resolved_request(
    server: &ServerState,
    deployment: Option<&ChatDeployment>,
) -> (String, RequestHeaders) {
    let mut args: Arguments = serde_json::from_str("{}").unwrap();
    if let Some(item) = deployment {
        let rows = &server.executor.deployments;
        let slot = rows.iter().position(|row| addr_eq(row, item)).unwrap();
        let params = &server.config.model_list[slot].litellm_params;
        args.api_base.clone_from(&params.api_base);
        args.api_key.clone_from(&params.api_key);
        let azure = &server.config.sections.azure_credentials;
        if azure.explicit_token_rows.contains(&slot)
            && let Some(token) = &azure.deployments[slot].azure_ad_token
        {
            args.extra.insert(
                "azure_ad_token".to_owned(),
                Json::Text(token.expose_secret().to_owned()),
            );
        }
    }
    let id = deployment.map(|row| row.model_id.as_str());
    let provider = Provider::resolve(server, &mut args, "azure", id, None)
        .await
        .unwrap();
    let params = Params::new();
    let headers = provider.validate_environment(CharacterEnvironment {
        api_key: None,
        headers: RequestHeaders::new(),
        model: "sora-2",
        litellm_params: &params,
    });
    let url = provider.complete_url("sora-2", None, &params).unwrap();
    (url, headers)
}

async fn get_with_token(app: Router, reader: &RecordingReader, token: &str) {
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AZURE_AD_TOKEN".to_owned(), token.to_owned());
    let request = Request::get("/videos/characters/char_9")
        .header("authorization", "Bearer sk-test")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[rstest]
#[case::omitted("")]
#[case::empty_reference(", azure_ad_token: os.environ/DEPLOYMENT_TOKEN")]
#[tokio::test]
async fn routed_token_observes_rotation(#[case] token_field: &str) {
    let hero = r#"{"id":"char_9","object":"character","created_at":12,"name":"hero"}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], hero);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test, completion_model: clip}}
model_list:
  - model_name: clip
    litellm_params: {{model: azure/sora-2, api_base: 'http://{}'{token_field}}}
    model_info: {{id: dep1}}",
        upstream.address
    );
    let lookup = BTreeMap::from([
        ("AZURE_AD_TOKEN".to_owned(), "stale-token".to_owned()),
        ("DEPLOYMENT_TOKEN".to_owned(), String::new()),
    ]);
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let (server, reader) = with_manager(&config);
    assert!(
        server
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    let app = router(Arc::new(server), Router::new(), Router::new());
    get_with_token(app.clone(), &reader, "first").await;
    get_with_token(app, &reader, "second").await;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    let [first, second] = sent.as_slice() else {
        panic!("both requests should reach Azure");
    };
    let first_headers = first.head.to_ascii_lowercase();
    let second_headers = second.head.to_ascii_lowercase();
    assert!(first_headers.contains("authorization: bearer first"));
    assert!(second_headers.contains("authorization: bearer second"));
}

#[rstest]
#[case::configured("stale-token", "", Some("Bearer stale-token"))]
#[case::reference("os.environ/DEPLOYMENT_TOKEN", "deployment", Some("Bearer deployment"))]
#[case::same_as_fallback(
    "os.environ/DEPLOYMENT_TOKEN",
    "stale-token",
    Some("Bearer stale-token")
)]
#[case::empty_reference("os.environ/DEPLOYMENT_TOKEN", "", None)]
#[case::empty("''", "", None)]
#[case::absent("null", "", None)]
#[tokio::test]
async fn routed_token_precedence(
    #[case] token: &str,
    #[case] reference: &str,
    #[case] configured: Option<&str>,
) {
    let source = format!(
        "model_list:
  - model_name: other
    litellm_params: {{model: azure/sora-2, api_base: https://other.example, azure_ad_token: other}}
  - model_name: clip
    litellm_params: {{model: azure/sora-2, api_base: https://azure.example, azure_ad_token: {token}}}"
    );
    let lookup = BTreeMap::from([
        ("AZURE_AD_TOKEN".to_owned(), "stale-token".to_owned()),
        ("DEPLOYMENT_TOKEN".to_owned(), reference.to_owned()),
    ]);
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let (server, reader) = with_manager(&config);
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AZURE_AD_TOKEN".to_owned(), "live".to_owned());
    let deployment = server.executor.deployments.last().unwrap();
    let (_, headers) = resolved_request(&server, Some(deployment)).await;
    assert_eq!(
        headers["Authorization"].expose_secret(),
        configured.unwrap_or("Bearer live")
    );
    reader.answers.lock().unwrap().clear();
    let (_, removed) = resolved_request(&server, Some(deployment)).await;
    assert_eq!(
        removed
            .get("Authorization")
            .map(SecretString::expose_secret),
        configured
    );
    let fields = Extra::from([("azure_ad_token".to_owned(), Json::Text("caller".to_owned()))]);
    let explicit = super::headers(&server, Some(1), None, &fields)
        .await
        .unwrap();
    assert_eq!(explicit["Authorization"].expose_secret(), "Bearer caller");
}

#[tokio::test]
async fn selected_deployment_keeps_its_own_key_and_base() {
    let source = "litellm_settings: {api_base: https://global.example, api_key: global}
model_list:
  - model_name: first
    litellm_params: {model: azure/sora-2, api_base: https://first.example, api_key: first}
    model_info: {id: shared}
  - model_name: clip
    litellm_params: {model: azure/command-a-03-2025, api_base: https://clip.example, api_key: clip}
    model_info: {id: shared}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let (server, reader) = with_manager(&config);
    let deployment = server.executor.deployments.last().unwrap();
    let (url, headers) = resolved_request(&server, Some(deployment)).await;
    assert_eq!(url, "https://clip.example/openai/v1/videos");
    assert_eq!(headers["api-key"].expose_secret(), "clip");
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn azure_prefix_ignores_openai_defaults() {
    let lookup = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "openai-key".to_owned()),
        (
            "OPENAI_BASE_URL".to_owned(),
            "https://openai.example/v1".to_owned(),
        ),
    ]);
    let config = ConfigLoader { lookup }
        .load(
            "model_list:
  - model_name: clip
    litellm_params: {model: azure/command-a-03-2025}",
        )
        .unwrap();
    let (server, reader) = with_manager(&config);
    let deployment = server.executor.deployments.first().unwrap();
    assert_eq!(deployment.api_base, "https://openai.example/v1");
    assert_eq!(
        deployment.api_key.as_ref().unwrap().expose_secret(),
        "openai-key"
    );
    reader.answers.lock().unwrap().extend([
        (
            "AZURE_API_BASE".to_owned(),
            "https://azure.example".to_owned(),
        ),
        ("AZURE_API_KEY".to_owned(), "azure-key".to_owned()),
    ]);
    let (url, headers) = resolved_request(&server, Some(deployment)).await;
    assert_eq!(url, "https://azure.example/openai/v1/videos");
    assert_eq!(headers["api-key"].expose_secret(), "azure-key");
    assert!(!headers.contains_key("Authorization"));
}

#[tokio::test]
async fn manager_key_and_endpoint_rotate() {
    let (server, reader) = with_manager(&empty_config());
    reader.answers.lock().unwrap().extend([
        ("AZURE_OPENAI_API_KEY".to_owned(), "preferred".to_owned()),
        ("AZURE_API_KEY".to_owned(), "legacy".to_owned()),
        (
            "AZURE_API_BASE".to_owned(),
            "https://first.example".to_owned(),
        ),
    ]);
    let (first_url, first) = resolved_request(&server, None).await;
    assert_eq!(first_url, "https://first.example/openai/v1/videos");
    assert_eq!(first["api-key"].expose_secret(), "preferred");
    assert!(!first.contains_key("Authorization"));
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["AZURE_OPENAI_API_KEY", "AZURE_API_BASE"]
    );
    reader.answers.lock().unwrap().extend([
        ("AZURE_OPENAI_API_KEY".to_owned(), "rotated".to_owned()),
        (
            "AZURE_API_BASE".to_owned(),
            "https://second.example".to_owned(),
        ),
    ]);
    let (second_url, second) = resolved_request(&server, None).await;
    assert_eq!(second_url, "https://second.example/openai/v1/videos");
    assert_eq!(second["api-key"].expose_secret(), "rotated");
}

#[tokio::test]
async fn manager_token_rotates_without_a_key() {
    let mut config = empty_config();
    config.sections.resource_sdk_settings.api_base = Some("https://global.example".to_owned());
    let (server, reader) = with_manager(&config);
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AZURE_AD_TOKEN".to_owned(), "first".to_owned());
    let (url, first) = resolved_request(&server, None).await;
    assert_eq!(url, "https://global.example/openai/v1/videos");
    assert_eq!(first["Authorization"].expose_secret(), "Bearer first");
    assert!(!first.contains_key("api-key"));
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["AZURE_OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_AD_TOKEN"]
    );
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AZURE_AD_TOKEN".to_owned(), "second".to_owned());
    let (_, second) = resolved_request(&server, None).await;
    assert_eq!(second["Authorization"].expose_secret(), "Bearer second");
    reader.answers.lock().unwrap().clear();
    let (_, removed) = resolved_request(&server, None).await;
    assert!(removed.is_empty());
}

#[rstest]
#[case::request("request", "request")]
#[case::deployment("", "deployment")]
#[tokio::test]
async fn request_key_wins(#[case] request: &str, #[case] expected: &str) {
    let (server, reader) = with_manager(&empty_config());
    let key = SecretString::from("deployment");
    let fields = Extra::from([
        ("api_key".to_owned(), Json::Text(request.to_owned())),
        ("azure_ad_token".to_owned(), Json::Text("token".to_owned())),
    ]);
    let headers = super::headers(&server, None, Some(&key), &fields)
        .await
        .unwrap();
    assert_eq!(headers["api-key"].expose_secret(), expected);
    assert!(!headers.contains_key("Authorization"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::caller(None, "Authorization", "Bearer caller")]
#[case::legacy_key(Some("managed"), "api-key", "managed")]
#[tokio::test]
async fn explicit_token_skips_manager_token(
    #[case] legacy: Option<&str>,
    #[case] header: &str,
    #[case] expected: &str,
) {
    let (server, reader) = with_manager(&empty_config());
    if let Some(key) = legacy {
        reader
            .answers
            .lock()
            .unwrap()
            .insert("AZURE_API_KEY".to_owned(), key.to_owned());
    }
    let fields = Extra::from([("azure_ad_token".to_owned(), Json::Text("caller".to_owned()))]);
    let headers = super::headers(&server, None, None, &fields).await.unwrap();
    assert_eq!(headers[header].expose_secret(), expected);
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"]
    );
}

#[tokio::test]
async fn deployment_base_and_global_key_skip_manager() {
    let source = "litellm_settings: {api_key: global, azure_key: secondary}
model_list:
  - model_name: clip
    litellm_params: {model: azure/sora-2, api_base: https://deployment.example}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let (server, reader) = with_manager(&config);
    let deployment = server.executor.deployments.first().unwrap();
    let (url, headers) = resolved_request(&server, Some(deployment)).await;
    assert_eq!(url, "https://deployment.example/openai/v1/videos");
    assert_eq!(headers["api-key"].expose_secret(), "global");
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn direct_token() {
    let env = BTreeMap::from([("AZURE_AD_TOKEN".to_owned(), "env".to_owned())]);
    let server = state_for(&empty_config());
    server
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(env);
    let headers = super::headers(&server, None, None, &Extra::new())
        .await
        .unwrap();
    assert_eq!(headers["Authorization"].expose_secret(), "Bearer env");
}

#[rstest]
#[case::configured(Some("configured"), Some("preferred"), "configured")]
#[case::preferred(None, Some("preferred"), "preferred")]
#[case::empty(None, Some(""), "legacy")]
#[case::legacy(None, None, "legacy")]
#[tokio::test]
async fn direct_key_order(
    #[case] configured: Option<&str>,
    #[case] preferred: Option<&str>,
    #[case] expected: &str,
) {
    let mut config = empty_config();
    config.sections.resource_sdk_settings.azure_key = configured.map(SecretString::from);
    let mut env = BTreeMap::from([
        ("AZURE_API_KEY".to_owned(), "legacy".to_owned()),
        ("AZURE_AD_TOKEN".to_owned(), "token".to_owned()),
    ]);
    if let Some(key) = preferred {
        env.insert("AZURE_OPENAI_API_KEY".to_owned(), key.to_owned());
    }
    let server = state_for(&config);
    server
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(env);
    let headers = super::headers(&server, None, None, &Extra::new())
        .await
        .unwrap();
    assert_eq!(headers["api-key"].expose_secret(), expected);
    assert!(!headers.contains_key("Authorization"));
}

#[rstest]
#[case::environment(None, "https://env.example/openai/v1/videos")]
#[case::blank(Some(""), "https://env.example/openai/v1/videos")]
#[case::configured(
    Some("https://global.example"),
    "https://global.example/openai/v1/videos"
)]
#[tokio::test]
async fn direct_base(#[case] configured: Option<&str>, #[case] expected: &str) {
    let mut config = empty_config();
    config.sections.resource_sdk_settings.api_base = configured.map(str::to_owned);
    let env = BTreeMap::from([
        (
            "AZURE_API_BASE".to_owned(),
            "https://env.example".to_owned(),
        ),
        ("AZURE_API_KEY".to_owned(), "key".to_owned()),
    ]);
    let server = state_for(&config);
    server
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(env);
    let (url, headers) = resolved_request(&server, None).await;
    assert_eq!(url, expected);
    assert_eq!(headers["api-key"].expose_secret(), "key");
}

#[tokio::test]
async fn unavailable_exchange() {
    let source = "model_list:
  - model_name: clip
    litellm_params: {model: azure/sora-2, azure_ad_token: oidc/source, client_id: client, tenant_id: tenant}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let server = state_for(&config);
    let catalog = video_router(&config).catalog_snapshot();
    let fields = &catalog.models.first().unwrap().litellm_params;
    let error = super::headers(&server, None, None, fields)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("credentials cannot be resolved"));
    assert!(!error.to_string().contains("oidc/source"));
}

#[test]
fn sovereign_authority_and_proxy() {
    let mut credentials = EntraParams::default().deployment_settings(&BTreeMap::new());
    credentials.client_id = Some("deployment".to_owned());
    credentials.client_secret = Some(SecretString::from("secret"));
    credentials.tenant_id = Some("tenant".to_owned());
    let original = BTreeMap::from([
        (
            "AZURE_AUTHORITY_HOST".to_owned(),
            "https://login.microsoftonline.us".to_owned(),
        ),
        ("HTTPS_PROXY".to_owned(), "http://proxy.example".to_owned()),
        ("AZURE_CLIENT_ID".to_owned(), "ambient".to_owned()),
        (
            "AZURE_CREDENTIAL".to_owned(),
            "ManagedIdentityCredential".to_owned(),
        ),
    ]);
    let provider = super::provider(&credentials, &original).unwrap();
    let env = &provider.tokens.environment;
    assert_eq!(
        env.get("AZURE_AUTHORITY_HOST"),
        original.get("AZURE_AUTHORITY_HOST")
    );
    assert_eq!(env.get("HTTPS_PROXY"), original.get("HTTPS_PROXY"));
    assert_eq!(env["AZURE_CLIENT_ID"], "deployment");
    assert_eq!(env["AZURE_CREDENTIAL"], "DefaultAzureCredential");
    assert_eq!(original["AZURE_CLIENT_ID"], "ambient");
}
