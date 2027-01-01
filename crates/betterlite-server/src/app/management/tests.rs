#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::{any, post};
use axum::{Json, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::error::class_message;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::discovery::discovery_inputs;
use super::{invitations, mount, mount_public};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::auth::route_match::admit;
use crate::invitation_routes::store::InvitationStoreError;
use crate::routes::tests::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MASTER: &str = "general_settings: {master_key: sk-master}";
const QUEUE: &str = "/queue/chat/completions";
const CHAT: &str = r#"{"model":"test","priority":0,"messages":[{"role":"user","content":"hi"}]}"#;
const MOCK: &str = "
general_settings: {master_key: sk-master, completion_model: test}
model_list:
  - model_name: test
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-mock, mock_response: queued}
";

fn config_with(source: &str, environment: &[(&str, &str)]) -> Config {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }.load(source).unwrap()
}

#[test]
fn discovery_uses_scalar_root_and_loaded_flags() {
    let config = config_with(
        "general_settings: {auto_redirect_ui_login_to_sso: true}",
        &[
            ("SERVER_ROOT_PATH", "/root"),
            ("SERVER_ROOT_PATHS", "/a,/b"),
            ("DISABLE_ADMIN_UI", "true"),
            ("LITELLM_ENABLE_MCP_STDIO", "true"),
            ("UI_PASSWORD", "configured"),
        ],
    );
    let inputs = discovery_inputs(&config);
    assert_eq!(inputs.server_root_path, "/root");
    assert_eq!(inputs.settings, config.sections.ui_discovery);
    assert!(inputs.settings.admin_ui_disabled.0);
    assert!(inputs.settings.mcp_stdio_enabled.0);
    assert!(inputs.settings.auto_redirect_ui_login_to_sso.0);
    assert!(inputs.hide_default_credentials_hint);
    assert!(!inputs.sso_configured);
    assert!(inputs.workers.is_empty());
}

#[test]
fn discovery_defaults_are_public_and_unconfigured() {
    let inputs = discovery_inputs(&empty_config());
    assert_eq!(inputs.server_root_path, "");
    assert_eq!(inputs.proxy_base_url, None);
    assert!(!inputs.hide_default_credentials_hint);
    assert!(!inputs.sso_configured);
    assert!(inputs.workers.is_empty());
}

#[rstest]
#[case::empty("")]
#[case::base_url("https://proxy.example.com/")]
fn discovery_preserves_base_url(#[case] url: &str) {
    let config = config_with("{}", &[("PROXY_BASE_URL", url)]);
    assert_eq!(
        discovery_inputs(&config).proxy_base_url.as_deref(),
        Some(url)
    );
}

#[rstest]
#[case::microsoft("MICROSOFT_CLIENT_ID", "", true)]
#[case::google("GOOGLE_CLIENT_ID", "", true)]
#[case::generic("GENERIC_CLIENT_ID", "", true)]
#[case::saml_url("SAML_IDP_METADATA_URL", "https://idp.example", true)]
#[case::saml_xml("SAML_IDP_METADATA_XML", "<idp/>", true)]
#[case::empty_url("SAML_IDP_METADATA_URL", "", false)]
#[case::empty_xml("SAML_IDP_METADATA_XML", "", false)]
fn discovery_uses_sso_presence(#[case] name: &str, #[case] value: &str, #[case] configured: bool) {
    let config = config_with("{}", &[(name, value)]);
    assert_eq!(discovery_inputs(&config).sso_configured, configured);
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn get_public(app: &Router, path: &str, content_type: &str) -> String {
    let request = Request::get(path).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), content_type);
    text(response).await
}

#[rstest]
#[case::shown("false", false)]
#[case::hidden("true", true)]
#[tokio::test]
async fn public_discovery_and_login_share_the_hint(#[case] value: &str, #[case] hidden: bool) {
    let config = config_with(
        MASTER,
        &[
            ("LITELLM_HIDE_DEFAULT_CREDENTIALS_HINT", value),
            ("GOOGLE_CLIENT_ID", "client"),
            ("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "true"),
        ],
    );
    let app = mount_public(Router::new(), &state_for(&config));
    let root = get_public(&app, "/.well-known/litellm-ui-config", "application/json").await;
    let prefixed = get_public(
        &app,
        "/litellm/.well-known/litellm-ui-config",
        "application/json",
    )
    .await;
    assert_eq!(root, prefixed);
    assert!(root.contains(r#""auto_redirect_to_sso":true"#));
    assert!(root.contains(&format!(r#""hide_default_credentials_hint":{hidden}"#)));
    let page = get_public(&app, "/fallback/login", "text/html; charset=utf-8").await;
    assert_eq!(page.contains("Default Credentials"), !hidden);
    assert!(!page.contains(r#"<div class="deprecation-banner">"#));
}

#[rstest]
#[case::login("/fallback/login")]
#[case::discovery("/.well-known/litellm-ui-config")]
#[case::prefixed("/litellm/.well-known/litellm-ui-config")]
#[tokio::test]
async fn public_paths_are_absent_from_keyed_mount(#[case] path: &str) {
    let app = mount(Router::new(), &state_for(&empty_config()));
    let response = app
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

fn request(method: Method, path: &str, body: &'static str, keyed: bool) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json");
    if keyed {
        builder = builder.header(AUTHORIZATION, "Bearer sk-master");
    }
    builder.body(Body::from(body)).unwrap()
}

#[rstest]
#[case::create(Method::POST, "/invitation/new", r#"{"user_id":"new"}"#)]
#[case::info(Method::GET, "/invitation/info?invitation_id=missing", "")]
#[case::update(
    Method::POST,
    "/invitation/update",
    r#"{"invitation_id":"missing","is_accepted":true}"#
)]
#[case::delete(Method::POST, "/invitation/delete", r#"{"invitation_id":"missing"}"#)]
#[tokio::test]
async fn invitations_require_a_key_before_database_access(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let state = state_for(&config_with(MASTER, &[]));
    let app = router(state, Router::new(), Router::new());
    let refused = app
        .clone()
        .oneshot(request(method.clone(), path, body, false))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .oneshot(request(method, path, body, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        text(response)
            .await
            .contains(CommonProxyErrors::DbNotConnectedError.as_str())
    );
}

#[tokio::test]
async fn queue_requires_a_key_and_observes_router_installation() {
    let state = state_for(&config_with(MOCK, &[]));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let refused = app
        .clone()
        .oneshot(request(Method::POST, QUEUE, CHAT, false))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let missing = app
        .clone()
        .oneshot(request(Method::POST, QUEUE, CHAT, true))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        text(missing)
            .await
            .contains(CommonProxyErrors::NoLlmRouter.as_str())
    );
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let response = app
        .oneshot(request(Method::POST, QUEUE, CHAT, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-litellm-priority").unwrap(), "0");
    assert_mock_reply(&text(response).await);
}

fn assert_mock_reply(body: &str) {
    assert!(body.contains(r#""function_call":null"#));
    assert!(body.contains(r#""tool_calls":null"#));
    assert!(body.contains(r#""provider_specific_fields":null"#));
    assert_eq!(body.matches("provider_specific_fields").count(), 1);
    assert!(!body.contains("moderation"));
    assert!(!body.contains("service_tier"));
    let answer: ChatResponse = serde_json::from_str(body).unwrap();
    assert_eq!(
        answer.choices.first().unwrap().message.content.as_deref(),
        Some("queued")
    );
}

#[tokio::test]
async fn queued_stream_uses_configured_completion_model() {
    let state = state_for(&config_with(MOCK, &[]));
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let app = router(state, Router::new(), Router::new());
    let body = r#"{"model":"other","priority":1,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let response = app
        .oneshot(request(Method::POST, QUEUE, body, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-litellm-priority"));
    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        "text/event-stream; charset=utf-8"
    );
    let frames = text(response).await;
    assert!(frames.contains("chat.completion.chunk"));
    assert_eq!(frames.matches("data: [DONE]").count(), 1);
}

#[rstest]
#[case::queue(QUEUE)]
#[case::update("/invitation/update")]
fn route_admission_is_exact_for_keyed_paths(#[case] path: &str) {
    admit(path, "POST").unwrap();
    assert!(admit(&format!("{path}/unrelated"), "POST").is_err());
}

#[rstest]
#[case::queue(Method::POST, QUEUE)]
#[case::create(Method::POST, "/invitation/new")]
#[case::info(Method::GET, "/invitation/info")]
#[case::update(Method::POST, "/invitation/update")]
#[case::delete(Method::POST, "/invitation/delete")]
#[tokio::test]
async fn missing_key_returns_401_without_server_state(#[case] method: Method, #[case] path: &str) {
    let config = config_with(MASTER, &[]);
    let settings = AuthSettings {
        master_key: config.general_settings.master_key,
        routes: config.sections.auth_route_patterns,
    };
    // Without the virtual-key pipeline the route's failure mapper handles the missing credential.
    let app = Router::new()
        .route(path, any(|| async { StatusCode::NO_CONTENT }))
        .layer(from_fn_with_state(settings, auth_route_patterns::stage));
    let response = app.oneshot(request(method, path, "", false)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(text(response).await.contains(r#""type":"auth_error""#));
}

#[rstest]
#[case::queue(QUEUE, CHAT)]
#[case::invitation("/invitation/new", r#"{"user_id":"new"}"#)]
#[tokio::test]
async fn protected_posts_are_only_on_the_keyed_mount(
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let state = state_for(&empty_config());
    let public = mount_public(Router::new(), &state)
        .oneshot(request(Method::POST, path, body, false))
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::NOT_FOUND);
    let protected = mount(Router::new(), &state)
        .oneshot(request(Method::POST, path, body, false))
        .await
        .unwrap();
    assert_eq!(protected.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn invitations_use_the_supplied_postgres_store() {
    let config = empty_config();
    let original = state_for(&config);
    let executor = Arc::clone(&original.executor);
    let mut values = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    values.db = Some(Arc::new(PostgresStore { pool: None }));
    let state = ServerState::new(&config, executor, Arc::new(values));
    let database = invitations::database(&state).unwrap();
    assert!(matches!(
        database.invitations.info("missing").await,
        Err(InvitationStoreError::Read(_))
    ));
}

#[tokio::test]
async fn queue_polls_the_live_model_catalog() {
    let state = state_for(&config_with(MOCK, &[]));
    let queue = invitations::queue(&state);
    let completion = queue.router.unwrap().completion;
    assert_eq!(completion.healthy_deployments("test"), 0);
    let caller = master_caller();
    let result = completion
        .complete(&caller.principal, &JsonMap::new(), false)
        .await;
    assert!(matches!(
        result,
        Err(error) if class_message(&error) == CommonProxyErrors::NoLlmRouter.as_str()
    ));
    state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert_eq!(completion.healthy_deployments("test"), 1);
    assert_eq!(completion.healthy_deployments("unknown"), 0);
}

#[tokio::test]
async fn booted_router_serves_public_discovery_without_credentials() {
    let state = state_for(&config_with(MASTER, &[]));
    let app = router(state, Router::new(), Router::new());
    let body = get_public(&app, "/.well-known/litellm-ui-config", "application/json").await;
    assert!(body.contains(r#""workers":[]"#));
    assert!(body.contains(r#""is_control_plane":false"#));
    assert!(body.contains(r#""sso_configured":false"#));
}

#[tokio::test]
async fn installed_router_preserves_priority_errors() {
    let state = state_for(&config_with(MOCK, &[]));
    state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    let app = router(state, Router::new(), Router::new());
    let body = r#"{"model":"test","messages":[{"role":"user","content":"hi"}]}"#;
    let response = app
        .oneshot(request(Method::POST, QUEUE, body, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(text(response).await.contains("priority"));
}

const TEXT_PATH: &str = "/v1/completions";
const TEXT_REPLY: &str = r#"{
    "id":"cmpl-text","object":"text_completion","created":1700000000,
    "model":"gpt-3.5-turbo-instruct",
    "choices":[{"index":0,"text":"bridged","finish_reason":"stop"}],
    "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}
}"#;
const CHAT_REPLY: &str = r#"{
    "id":"chatcmpl-qualified","object":"chat.completion","created":1700000000,
    "model":"fixture",
    "choices":[{"index":0,"message":{"role":"assistant","content":"qualified"},"finish_reason":"stop"}],
    "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}
}"#;

async fn queued_provider(model: &str, path: &str, reply: &'static str, streaming: bool) -> String {
    let (media, body) = if streaming {
        (
            "text/event-stream",
            r#"{"model":"test","priority":0,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        )
    } else {
        ("application/json", CHAT)
    };
    let provider = Router::new().route(
        path,
        post(move || async move { ([(CONTENT_TYPE, media)], reply) }),
    );
    queue_against(model, provider, body, "").await
}

async fn queue_against(
    model: &str,
    provider: Router,
    body: &'static str,
    settings: &str,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    let yaml = format!(
        "{MASTER}\n{settings}model_list:\n  - model_name: test\n    litellm_params: {{model: '{model}', api_key: sk-test, api_base: 'http://{address}/v1'}}"
    );
    let state = state_for(&config_with(&yaml, &[]));
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let response = router(state, Router::new(), Router::new())
        .oneshot(request(Method::POST, QUEUE, body, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_body = text(response).await;
    tasks.shutdown().await;
    response_body
}

// the router's chat attempt reads the executor's empty catalog (server/chat_setup.rs), so /chat/completions drops user for a catalog model too
#[rstest]
#[case::catalog(
    "openai/gpt-4o-mini",
    r#"{"model":"test","priority":0,"user":"caller","messages":[{"role":"user","content":"hi"}]}"#,
    None
)]
#[case::allowed_user(
    "openai/gpt-4o-mini",
    r#"{"model":"test","priority":0,"user":"","allowed_openai_params":["user"],"messages":[{"role":"user","content":"hi"}]}"#,
    Some("")
)]
#[case::explicit_drop(
    "openai/gpt-4o-mini",
    r#"{"model":"test","priority":0,"user":"caller","additional_drop_params":["user"],"messages":[{"role":"user","content":"hi"}]}"#,
    None
)]
#[case::uncataloged(
    "openai/custom-model",
    r#"{"model":"test","priority":0,"user":"caller","messages":[{"role":"user","content":"hi"}]}"#,
    None
)]
#[tokio::test]
async fn queued_user_follows_deployment_policy(
    #[case] model: &str,
    #[case] body: &'static str,
    #[case] expected: Option<&str>,
) {
    let (_response, fields) =
        capture_queued_request(model, "/v1/chat/completions", CHAT_REPLY, body).await;
    assert_eq!(fields.get("user").and_then(JsonValue::as_str), expected);
    assert!(!fields.contains_key("allowed_openai_params"));
    assert!(!fields.contains_key("additional_drop_params"));
}

// the row leaves the router while its call is pending, and the reply keeps the shape read from the catalog the call began with
#[tokio::test]
async fn queued_reply_survives_a_row_removed_mid_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let yaml = format!(
        "{MASTER}\nmodel_list:\n  - model_name: test\n    litellm_params: {{model: 'openai/gpt-4o-mini', api_key: sk-test, api_base: 'http://{address}/v1'}}"
    );
    let state = state_for(&config_with(&yaml, &[]));
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let handle = Arc::clone(&state.shared.router);
    let provider = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let live = handle.get().unwrap();
            *live.catalog.write().unwrap() = Arc::new(DeploymentCatalog::default());
            async move { ([(CONTENT_TYPE, "application/json")], CHAT_REPLY) }
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    let response = router(Arc::clone(&state), Router::new(), Router::new())
        .oneshot(request(Method::POST, QUEUE, CHAT, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("qualified"));
    let live = state.shared.router.get().unwrap();
    assert!(live.catalog_snapshot().models.is_empty());
    tasks.shutdown().await;
}

async fn capture_queued_request(
    model: &str,
    path: &str,
    reply: &'static str,
    body: &'static str,
) -> (String, JsonMap) {
    let (sender, mut received) = mpsc::channel(1);
    let provider = Router::new().route(
        path,
        post(move |Json(fields): Json<JsonMap>| {
            sender.try_send(fields).unwrap();
            async move { ([(CONTENT_TYPE, "application/json")], reply) }
        }),
    );
    let response = queue_against(model, provider, body, "").await;
    (response, received.try_recv().unwrap())
}

#[rstest]
#[case::tagged("text-completion-openai/gpt-3.5-turbo-instruct")]
#[case::bare("gpt-3.5-turbo-instruct")]
#[case::bare_fine_tune("ft:babbage-002")]
#[tokio::test]
async fn queued_text_deployments_return_chat_messages(#[case] model: &str) {
    let body = queued_provider(model, TEXT_PATH, TEXT_REPLY, false).await;
    assert!(body.contains(r#""function_call":null"#));
    assert!(!body.contains("moderation"));
    let answer: ChatResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(answer.object, "chat.completion");
    assert_eq!(
        answer.choices.first().unwrap().message.content.as_deref(),
        Some("bridged")
    );
}

#[rstest]
#[case::babbage("openai/ft:babbage-002")]
#[case::davinci("openai/ft:davinci-002")]
#[tokio::test]
async fn queued_fine_tune_retains_text_choices(#[case] model: &str) {
    let input = r#"{"model":"test","priority":0,"user":"caller","messages":[{"role":"user","content":"hi"}]}"#;
    let (body, fields) = capture_queued_request(model, TEXT_PATH, TEXT_REPLY, input).await;
    assert_eq!(
        fields.get("user").and_then(JsonValue::as_str),
        Some("caller")
    );
    assert!(!fields.contains_key("allowed_openai_params"));
    assert!(body.contains(r#""system_fingerprint":null"#));
    assert!(body.contains(r#""logprobs":null"#));
    assert!(!body.contains("moderation"));
    let answer: CompletionResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        answer.choices.first().unwrap().text.as_deref(),
        Some("bridged")
    );
}

#[tokio::test]
async fn queued_text_stream_converts_provider_events() {
    let reply = concat!(
        r#"data: {"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"bridged","index":0,"logprobs":null,"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"","index":0,"logprobs":null,"finish_reason":"stop"}]}"#,
        "\n\ndata: [DONE]\n\n",
    );
    let body = queued_provider(
        "text-completion-openai/gpt-3.5-turbo-instruct",
        TEXT_PATH,
        reply,
        true,
    )
    .await;
    assert!(body.contains("chat.completion.chunk"));
    assert!(body.contains(r#""content":"bridged""#));
    assert_eq!(body.matches("data: [DONE]").count(), 1);
}

#[rstest]
#[case::xai("xai/grok-2", false)]
#[case::mistral("mistral/mistral-large-latest", false)]
#[case::codestral("codestral/codestral-latest", true)]
#[case::cerebras("cerebras/llama-3.1-8b", true)]
#[case::deepseek("deepseek/deepseek-chat", false)]
#[case::registry("veniceai/llama-3.3-70b", true)]
#[tokio::test]
async fn queued_shared_adapter_resolves_provider_prefix(#[case] model: &str, #[case] sdk: bool) {
    let body = queued_provider(model, "/v1/chat/completions", CHAT_REPLY, false).await;
    assert!(body.contains(r#""function_call":null"#));
    assert_eq!(body.contains(r#""moderation":null"#), sdk);
    assert_eq!(body.contains(r#""service_tier":null"#), sdk);
    assert_eq!(body.contains(r#""provider_specific_fields":null"#), !sdk);
    assert_eq!(
        body.contains(r#""provider_specific_fields":{"refusal":null}"#),
        sdk
    );
    let answer: ChatResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        answer.choices.first().unwrap().message.content.as_deref(),
        Some("qualified")
    );
}

#[tokio::test]
async fn queued_openai_response_keeps_populated_fields_across_choices() {
    let reply = r#"{
        "id":"chatcmpl-tools","object":"chat.completion","created":1700000000,
        "model":"gpt-4o-mini","system_fingerprint":"fp_123","service_tier":"default",
        "choices":[
            {"index":0,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"},
            {"index":1,"message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}
        ],
        "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,
            "prompt_tokens_details":{"cached_tokens":2}}
    }"#;
    let body = queued_provider("openai/gpt-4o-mini", "/v1/chat/completions", reply, false).await;
    assert_eq!(body.matches(r#""function_call":null"#).count(), 2);
    assert_eq!(body.matches(r#""tool_calls":null"#).count(), 1);
    assert!(body.contains(r#""id":"call_1""#));
    assert!(body.contains(r#""system_fingerprint":"fp_123""#));
    assert!(body.contains(r#""service_tier":"default""#));
    assert!(body.contains(r#""cached_tokens":2"#));
}

#[tokio::test]
async fn queued_openai_response_keeps_nullable_model_fields() {
    let body = queued_provider(
        "openai/gpt-4o-mini",
        "/v1/chat/completions",
        CHAT_REPLY,
        false,
    )
    .await;
    let expected = r#"{
        "id":"chatcmpl-qualified","object":"chat.completion","created":1700000000,
        "model":"test","system_fingerprint":null,"moderation":null,"service_tier":null,
        "choices":[{
            "index":0,"finish_reason":"stop","provider_specific_fields":{},
            "message":{"role":"assistant","content":"qualified","tool_calls":null,
                "function_call":null,"provider_specific_fields":{"refusal":null}}
        }],
        "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,
            "completion_tokens_details":null,"prompt_tokens_details":null}
    }"#;
    assert_eq!(
        serde_json::from_str::<JsonObject>(&body).unwrap(),
        serde_json::from_str::<JsonObject>(expected).unwrap()
    );
}

#[tokio::test]
async fn queue_retries_an_upstream_500_on_the_router() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&attempts);
    let provider = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let attempt = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                let status = if attempt == 0 {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::OK
                };
                (status, [(CONTENT_TYPE, "application/json")], CHAT_REPLY)
            }
        }),
    );
    let settings = "router_settings: {num_retries: 1, retry_after: 0}\n";
    let body = queue_against("openai/gpt-4o-mini", provider, CHAT, settings).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(body.contains(r#""content":"qualified""#));
}

#[tokio::test]
async fn queue_strips_proxy_owned_keys_before_the_router() {
    let body = r#"{"model":"test","priority":0,"mock_response":"caller mock","router_settings_override":{"num_retries":3},"messages":[{"role":"user","content":"hi"}]}"#;
    let (response, fields) = capture_queued_request(
        "openai/gpt-4o-mini",
        "/v1/chat/completions",
        CHAT_REPLY,
        body,
    )
    .await;
    assert!(response.contains(r#""content":"qualified""#));
    assert!(!response.contains("caller mock"));
    let leaked: Vec<&String> = fields
        .keys()
        .filter(|key| {
            matches!(
                key.as_str(),
                "priority"
                    | "mock_response"
                    | "router_settings_override"
                    | "proxy_server_request"
                    | "metadata"
            )
        })
        .collect();
    assert!(leaked.is_empty(), "{leaked:?} reached the provider");
}
