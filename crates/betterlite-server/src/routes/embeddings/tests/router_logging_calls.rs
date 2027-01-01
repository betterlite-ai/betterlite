use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::super::vertex::Settings;
use super::embedding_routes;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::completions;
use crate::routes::tests::{executor_and_shared, state_for, state_in};
use async_trait::async_trait;
use axum::http::{HeaderValue, StatusCode};
use axum::{Extension, Router, body::to_bytes};
use betterlite_config::{
    loader::ConfigLoader,
    sections::{deployment_construction::RouterConstruction, settings::JsonValue},
    types::Config,
};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::error::GenericError;
use indexmap::IndexMap;
use rstest::rstest;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use tower::ServiceExt as _;

use super::{
    EMBEDDING_ANSWER, ErrorEnvelope,
    adapters::{AWS, FOUNDRY, TEXT, routes},
    credentials::{Issuer, check_tokens},
    installed, post,
};
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};
use crate::state::ServerState;

pub(crate) struct Endpoint {
    pub(crate) model: &'static str,
    pub(crate) path: &'static str,
    pub(crate) request: &'static str,
    pub(crate) answer: &'static str,
}

const EMBEDDING: Endpoint = Endpoint {
    model: "openai/text-embedding-3-small",
    path: "/v1/embeddings",
    request: r#"{"model":"routed","input":"hi"}"#,
    answer: EMBEDDING_ANSWER,
};
const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const BROKEN: &str = r#"{"error":{"message":"failed","type":"server_error"}}"#;
const RETRIES: &str = "router_settings: {num_retries: 1, retry_after: 0}";

#[derive(Default)]
struct Attempts(Mutex<Vec<(String, Option<String>)>>);

#[async_trait]
impl CallbackLogger for Attempts {
    fn callback_name(&self) -> &'static str {
        "deployment_attempts"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0
            .lock()
            .unwrap()
            .push(("failure".to_owned(), event.payload.model_id.clone()));
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0
            .lock()
            .unwrap()
            .push(("success".to_owned(), event.payload.model_id.clone()));
        Ok(())
    }
}

fn recording(state: &Arc<ServerState>) -> Arc<Attempts> {
    let events = Arc::new(Attempts::default());
    record_successes(state, &events);
    let registration = state.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: events.callback_name().to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Attempts>::clone(&events)),
        CallbackList::Failure,
    );
    assert_eq!(registration, Registration::Registered);
    events
}

impl Endpoint {
    pub(crate) async fn path_model(&self, path: &str) {
        let upstream = serve(reply("200 OK", &JSON, self.answer), Duration::ZERO).unwrap();
        let extra = format!(
            "  - model_name: org/model\n    model_info: {{id: path-model}}\n    litellm_params: {{model: {}, api_key: path-key, api_base: http://{}/v1}}\ngeneral_settings: {{master_key: oracle-master}}",
            self.model, upstream.address
        );
        let (app, state, _) = routed_app(self.model, upstream.address, &extra).await;
        let denied = app
            .clone()
            .oneshot(posted(path, self.request))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let mut request = posted(path, self.request);
        request.headers_mut().insert(
            "authorization",
            HeaderValue::from_static("Bearer oracle-master"),
        );
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-litellm-model-id"], "path-model");
        assert!(upstream.finish().unwrap().head.contains("Bearer path-key"));
        drain_tasks(&state).await;
    }

    pub(crate) async fn retry(&self) {
        let server = serve_each(vec![
            reply("500 Internal Server Error", &JSON, BROKEN),
            reply("200 OK", &JSON, self.answer),
        ])
        .unwrap();
        let (app, state, _) = routed_app(self.model, server.address, RETRIES).await;
        let response = app.oneshot(posted(self.path, self.request)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-litellm-attempted-retries"], "1");
        assert_eq!(server.finish().unwrap().len(), 2);
        drain_tasks(&state).await;
    }

    pub(crate) async fn logging(&self) {
        let first = serve(
            reply("500 Internal Server Error", &JSON, BROKEN),
            Duration::ZERO,
        )
        .unwrap();
        let second = serve(
            reply("200 OK", &JSON, &self.provider_answer()),
            Duration::ZERO,
        )
        .unwrap();
        let settings = format!(
            "      weight: 1\n    model_info: {{id: first}}\n  - model_name: routed\n    model_info: {{id: second}}\n    litellm_params: {{model: {}, api_key: backup, api_base: http://{}/v1, weight: 0}}\n{RETRIES}",
            self.model, second.address
        );
        let (app, state, _) = routed_app(self.model, first.address, &settings).await;
        let seen = recording(&state);
        let response = exchanged(app, posted(self.path, self.request), second).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        assert_eq!(response.headers["x-litellm-model-id"], "second");
        assert!(first.finish().unwrap().head.contains("Bearer sk-test"));
        drain_tasks(&state).await;
        assert_eq!(
            *seen.0.lock().unwrap(),
            [
                ("failure".to_owned(), Some("first".to_owned())),
                ("success".to_owned(), Some("second".to_owned())),
            ]
        );
    }

    pub(crate) async fn cooled(&self, retry_after: bool) {
        let server = serve(reply("401 Unauthorized", &JSON, BROKEN), Duration::ZERO).unwrap();
        let settings =
            "    model_info: {id: cooled}\nrouter_settings: {num_retries: 0, cooldown_time: 30.0}";
        let (app, state, _) = routed_app(self.model, server.address, settings).await;
        let first = app
            .clone()
            .oneshot(posted(self.path, self.request))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
        let _only = server.finish().unwrap();
        let second = app.oneshot(posted(self.path, self.request)).await.unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second.headers().contains_key("retry-after"), retry_after);
        drain_tasks(&state).await;
    }

    pub(crate) async fn added(&self) {
        let server = serve(reply("200 OK", &JSON, self.answer), Duration::ZERO).unwrap();
        let (app, state, _) = routed_app(self.model, server.address, "").await;
        let live = state.shared.router.get().unwrap();
        let mut catalog = (*live.catalog_snapshot()).clone();
        let params = format!(
            r#"{{"model":"{}","api_base":"http://{}/v1","api_key":"live-key"}}"#,
            self.model, server.address
        );
        let row = DeploymentSpec {
            model_name: String::from("added"),
            litellm_params: serde_json::from_str(&params).unwrap(),
            model_info: serde_json::from_str(r#"{"id":"live-deployment"}"#).unwrap(),
            extra: IndexMap::new(),
        };
        catalog.index_patterns(&row).unwrap();
        catalog.model_names.insert(row.model_name.clone());
        catalog.push(row);
        *live.catalog.write().unwrap() = Arc::new(catalog);
        let request = posted(self.path, &self.request.replace("routed", "added"));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-litellm-model-id"], "live-deployment");
        assert!(server.finish().unwrap().head.contains("Bearer live-key"));
        drain_tasks(&state).await;
    }
}

#[rstest]
#[case::engines("/engines/org/model/embeddings")]
#[case::deployments("/openai/deployments/org/model/embeddings")]
#[tokio::test]
async fn router_slash_model(#[case] path: &str) {
    EMBEDDING.path_model(path).await;
}

#[tokio::test]
async fn router_added_after_startup() {
    EMBEDDING.added().await;
}

#[tokio::test]
async fn router_retries_provider() {
    EMBEDDING.retry().await;
}

#[tokio::test]
async fn router_logging_deployments() {
    EMBEDDING.logging().await;
}

#[tokio::test]
async fn router_logging_cooldown() {
    EMBEDDING.cooled(true).await;
}

pub(crate) async fn routed_app(
    model: &str,
    address: SocketAddr,
    extra: &str,
) -> (Router, Arc<ServerState>, TestProxyLogging) {
    let (app, state, hooks) = hooked_app(model, address, extra).await;
    ensure_router(&state);
    (app, state, hooks)
}

pub(crate) fn ensure_router(state: &ServerState) {
    if state.shared.router.get().is_none() {
        let settings = RouterConstruction::default();
        assert!(
            state
                .shared
                .router
                .install_from_config(&state.config, false, settings)
                .unwrap()
        );
    }
}

struct InstallFirst {
    group: String,
    handle: Arc<RouterHandle>,
    config: Config,
}

#[async_trait]
impl ModelReadThrough for InstallFirst {
    async fn attempt_model(&self, name: &str) -> bool {
        assert_eq!(name, self.group);
        assert!(self.handle.get().is_none());
        self.handle
            .install_from_config(&self.config, false, RouterConstruction::default())
            .unwrap()
    }
}

impl Endpoint {
    fn provider_answer(&self) -> String {
        let mut answer: JsonValue = serde_json::from_str(self.answer).unwrap();
        answer["model"] = JsonValue::from("provider-revision");
        answer.to_string()
    }

    pub(crate) async fn fallback(
        &self,
        field: &str,
        original: JsonValue,
        replacement: &JsonValue,
        policy: &str,
    ) {
        let context = r#"{"error":{"message":"This model's maximum context length is 4096 tokens.","type":"invalid_request_error","code":"context_length_exceeded","param":"prompt"}}"#;
        let policy_block = r#"{"error":{"message":"Invalid prompt violating our usage policy","type":"invalid_request_error","code":"content_policy_violation","param":"input"}}"#;
        let error = match policy {
            "fallbacks" => reply("500 Internal Server Error", &JSON, BROKEN),
            "content_policy_fallbacks" => reply("400 Bad Request", &JSON, policy_block),
            _ => reply("400 Bad Request", &JSON, context),
        };
        let first = serve(error, Duration::ZERO).unwrap();
        let second = serve(
            reply("200 OK", &JSON, &self.provider_answer()),
            Duration::ZERO,
        )
        .unwrap();
        let extra = format!(
            "  - model_name: backup\n    litellm_params: {{model: {}, api_key: backup, api_base: http://{}/v1}}\nrouter_settings:\n  num_retries: 0\n  {policy}: [{{routed: [{{model: backup, {field}: {replacement}}}]}}]",
            self.model, second.address
        );
        let (app, state, _) = routed_app(self.model, first.address, &extra).await;
        let mut request: JsonValue = serde_json::from_str(self.request).unwrap();
        request[field] = original;
        let response = exchanged(app, posted(self.path, &request.to_string()), second).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        assert_eq!(response.headers["x-litellm-attempted-fallbacks"], "1");
        assert_eq!(response.headers["x-litellm-model-group"], "backup");
        let primary: JsonValue = serde_json::from_str(&first.finish().unwrap().body).unwrap();
        let backup: JsonValue = serde_json::from_str(&response.sent).unwrap();
        assert_eq!(primary[field], request[field]);
        assert_eq!(&backup[field], replacement);
        assert!(backup.get("api_key").is_none());
        let body: JsonValue = serde_json::from_str(&response.body).unwrap();
        assert_eq!(body["model"], "provider-revision");
        drain_tasks(&state).await;
    }

    pub(crate) fn startup(&self, address: SocketAddr, group: &str) -> Config {
        let source = format!(
            "model_list:\n  - model_name: {group}\n    litellm_params: {{model: {}, api_key: deployment, api_base: http://{}/v1}}",
            self.model, address
        );
        ConfigLoader {
            lookup: BTreeMap::new(),
        }
        .load(&source)
        .unwrap()
    }

    pub(crate) async fn empty_handle(&self, refresh: bool) {
        let upstream = serve(reply("200 OK", &JSON, self.answer), Duration::ZERO).unwrap();
        let mut body: JsonValue = serde_json::from_str(self.request).unwrap();
        let group = body["model"].as_str().unwrap().to_owned();
        let config = self.startup(upstream.address, &group);
        let mut state = state_for(&config);
        assert!(state.shared.router.get().is_none());
        let port: Option<Arc<dyn ModelReadThrough>> = if refresh {
            let installer = InstallFirst {
                group,
                handle: Arc::clone(&state.shared.router),
                config,
            };
            Some(Arc::new(installer))
        } else {
            body["model"] = JsonValue::from(self.model);
            body["api_base"] = JsonValue::from(format!("http://{}/v1", upstream.address));
            body["api_key"] = JsonValue::from("direct-key");
            None
        };
        let slot = &mut Arc::get_mut(&mut state).unwrap().model_read_through;
        slot.read_through = port.clone();
        let router = if self.path == EMBEDDING.path {
            let chat = Arc::clone(&state.executor);
            embedding_routes(chat, None, port, state.embedding_runtimes())
        } else {
            completions::routes(&state)
        };
        let app = router.layer(Extension(Arc::clone(&state)));
        let request = posted(self.path, &body.to_string());
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers.contains_key("x-litellm-model-group"), refresh);
        assert_eq!(headers.contains_key("x-litellm-model-name"), refresh);
        let sent = upstream.finish().unwrap();
        let token = if refresh { "deployment" } else { "direct-key" };
        assert!(sent.head.contains(&format!("Bearer {token}")));
        assert_eq!(state.shared.router.get().is_some(), refresh);
    }

    pub(crate) async fn raw_model(&self) {
        let upstream = serve(
            reply("200 OK", &JSON, &self.provider_answer()),
            Duration::ZERO,
        )
        .unwrap();
        let (app, state, _) = routed_app(self.model, upstream.address, "").await;
        let mut request: JsonValue = serde_json::from_str(self.request).unwrap();
        request["metadata"] =
            serde_json::from_str(r#"{"_complexity_router_return_raw_model_name":true}"#).unwrap();
        let response = exchanged(app, posted(self.path, &request.to_string()), upstream).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        let answer: JsonValue = serde_json::from_str(&response.body).unwrap();
        assert_eq!(answer["model"], "provider-revision");
        drain_tasks(&state).await;
    }
}

#[tokio::test]
async fn router_overrides_embedding_dimensions_on_fallback() {
    EMBEDDING
        .fallback(
            "dimensions",
            JsonValue::from(512_i64),
            &JsonValue::from(256_i64),
            "fallbacks",
        )
        .await;
}

#[tokio::test]
async fn router_first_embedding() {
    EMBEDDING.empty_handle(true).await;
    EMBEDDING.empty_handle(false).await;
}

fn colliding_startup(mock: &str, mock_client: bool) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: unrelated
    model_info: {{id: text-embedding-3-small}}
    litellm_params:
      model: openai/text-embedding-3-large
      api_base: http://127.0.0.1:1/v1
      api_key: deployment
      dimensions: 256
      extra_headers: {{x-startup-only: configured}}
      {mock}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let (mut executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let id = "text-embedding-3-small";
    assert_eq!(executor.mock.responses.contains_key(id), !mock.is_empty());
    let clients = Arc::make_mut(&mut executor.client.deployments);
    clients.get_mut(id).unwrap().network_mock = mock_client;
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

async fn direct_embedding(environment: BTreeMap<String, String>, body: &str) {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []")
    .unwrap();
    let state = state_in(&config, environment.clone());
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(environment);
    assert!(state.shared.router.get().is_none());
    let chat = Arc::clone(&state.executor);
    let app = embedding_routes(chat, None, None, state.embedding_runtimes())
        .layer(Extension(Arc::clone(&state)));
    let response = app.oneshot(posted(EMBEDDING.path, body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_direct_bedrock_base() {
    let answer = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;
    let upstream = serve(reply("200 OK", &JSON, answer), Duration::ZERO).unwrap();
    let environment = BTreeMap::from([(
        "AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(),
        "http://127.0.0.1:1".to_owned(),
    )]);
    let body = format!(
        r#"{{"model":"bedrock/amazon.titan-embed-text-v2:0","input":"hello","api_base":"http://{}",
        "aws_region_name":"eu-west-1","aws_access_key_id":"direct-access","aws_secret_access_key":"direct-secret",
        "aws_session_token":"session-token"}}"#,
        upstream.address
    );
    direct_embedding(environment, &body).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST /model/amazon.titan-embed-text-v2%3A0/invoke HTTP/1.1"
    );
    assert!(sent.head.contains("Credential=direct-access/"));
    assert!(sent.head.contains("/eu-west-1/bedrock/aws4_request"));
    assert!(sent.head.contains("x-amz-security-token: session-token"));
    assert!(!sent.body.contains("direct-secret"));
    assert!(!sent.body.contains("session-token"));
}

fn assert_invalid_secret(result: &Result<Settings, GenericError>, field: &str, secret: &str) {
    let Err(error) = result else {
        panic!("invalid credential must be rejected");
    };
    assert_eq!(class_status(&error.class()), Some(400));
    let message = error.to_string();
    assert!(message.contains(field));
    assert!(!message.contains(secret));
    assert!(!format!("{error:?}").contains(secret));
}

#[rstest]
#[case::aws("aws_session_token")]
#[case::azure("azure_ad_token")]
#[case::api_key("api_key")]
fn router_direct_invalid_secret(#[case] field: &str) {
    let raw = format!(r#"{{"model":"azure_ai/embed","{field}":123456789}}"#);
    let params = serde_json::from_str(&raw).unwrap();
    let result = Settings::direct(&params, &BTreeMap::new());
    assert_invalid_secret(&result, field, "123456789");
}

#[rstest]
#[case::aws("aws_session_token")]
#[case::token("azure_ad_token")]
#[case::service_principal("client_secret")]
#[case::password("azure_password")]
fn router_routed_invalid_secret(#[case] field: &str) {
    let settings = Settings::direct(&JsonObject::new(), &BTreeMap::new()).unwrap();
    let invalid = Json::List(vec![Json::Text("secret-value".to_owned())]);
    let params = JsonObject::from([(field.to_owned(), invalid)]);
    assert_invalid_secret(&settings.routed(&params, None), field, "secret-value");
}

#[test]
fn router_rejects_env_on_attempt() {
    let field = "azure_scope";
    let original = JsonObject::from([(field.to_owned(), Json::Text("original".to_owned()))]);
    let settings = Settings::direct(&original, &BTreeMap::new()).unwrap();
    let value = Json::Text("os.environ/OTHER_SCOPE".to_owned());
    let args = JsonObject::from([(field.to_owned(), value)]);
    let result = settings.routed(&args, Some(&original));
    assert_invalid_secret(&result, field, "OTHER_SCOPE");
}

fn foundry_reference(address: SocketAddr) -> String {
    format!(
        "- model_name: emb\n  litellm_params: {{model: azure_ai/embed, api_base: http://{address}, azure_ad_token: os.environ/EMBED_KEY, azure_scope: original}}"
    )
}

#[rstest]
#[case::scope("azure_scope", "OTHER_SCOPE")]
#[case::same_reference("azure_ad_token", "EMBED_KEY")]
#[case::aws("aws_session_token", "OTHER_SESSION")]
#[case::api_key("api_key", "OTHER_KEY")]
#[tokio::test]
async fn router_rejects_env_override(#[case] field: &str, #[case] variable: &str) {
    let upstream = serve(reply("200 OK", &JSON, FOUNDRY), Duration::ZERO).unwrap();
    let list = foundry_reference(upstream.address);
    let app = routes(installed(&list, &list));
    let body = format!(r#"{{"model":"emb","input":"hello","{field}":"os.environ/{variable}"}}"#);
    let bytes = post(app, &body, StatusCode::BAD_REQUEST).await;
    let answer: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
    assert!(answer.error.message.contains(field));
    assert!(!answer.error.message.contains(variable));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::startup(false)]
#[case::catalog(true)]
#[tokio::test]
async fn router_deployment_env_auth(#[case] catalog: bool) {
    let upstream = serve(reply("200 OK", &JSON, FOUNDRY), Duration::ZERO).unwrap();
    let list = foundry_reference(upstream.address);
    let state = if catalog {
        installed(&list, &list)
    } else {
        let loader = ConfigLoader {
            lookup: BTreeMap::from([("EMBED_KEY".to_owned(), "loader".to_owned())]),
        };
        let config = loader.load(&format!("model_list:\n{list}")).unwrap();
        state_in(&config, loader.lookup)
    };
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    check_tokens(vec![upstream.finish().unwrap()], &["loader"]);
}

#[test]
fn router_direct_typed_credentials() {
    let params = serde_json::from_str(
        r#"{
        "model":"bedrock/amazon.titan-embed-text-v2:0","api_key":"provider-key",
        "aws_secret_access_key":"request-secret","aws_web_identity_token":"identity-token",
        "azure_ad_token":"entra-token","aws_session_tags":[{"Key":"team","Value":"support"}]
    }"#,
    )
    .unwrap();
    let env = BTreeMap::from([("AWS_ACCESS_KEY_ID".to_owned(), "env-access".to_owned())]);
    let settings = Settings::direct(&params, &env).unwrap();
    let aws = settings.aws.deployments.first().unwrap();
    assert!(settings.configured.key);
    assert!(aws.access_key_id.is_some());
    assert!(aws.secret_access_key.is_some());
    assert!(aws.web_identity_token.is_some());
    assert!(aws.session_tags.is_some());
    assert!(settings.row.token.is_some());
    let debug = format!("{aws:?} {:?}", settings.row.token);
    assert!(!debug.contains("request-secret"));
    assert!(!debug.contains("identity-token"));
    assert!(!debug.contains("env-access"));
    assert!(!debug.contains("entra-token"));
}

#[tokio::test]
async fn router_foundry_token_override() {
    let upstream = serve(reply("200 OK", &JSON, FOUNDRY), Duration::ZERO).unwrap();
    let extra = format!(
        "  - model_name: identity\n    model_info: {{id: foundry}}\n    litellm_params: {{model: azure_ai/embed, api_base: http://{}/v1, azure_ad_token: deployment-token}}",
        upstream.address
    );
    let (app, state, _) = routed_app(EMBEDDING.model, upstream.address, &extra).await;
    let body = r#"{"model":"identity","input":["hello"],"azure_ad_token":"request-token"}"#;
    let response = app.oneshot(posted(EMBEDDING.path, body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "foundry");
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Bearer request-token"));
    assert!(!sent.head.contains("deployment-token"));
    assert!(!sent.body.contains("request-token"));
    drain_tasks(&state).await;
}

#[rstest]
#[case::principal(
    "tenant_id: original-tenant, client_secret: original-secret",
    r#"{"model":"emb","input":"hello","tenant_id":"tenant","client_id":"client","client_secret":"private-secret","azure_scope":"custom"}"#,
    "acquired"
)]
#[case::password(
    "azure_username: original-user, azure_password: original-password",
    r#"{"model":"emb","input":"hello","client_id":"client","azure_username":"user","azure_password":"password","azure_scope":"custom"}"#,
    "user-token"
)]
#[tokio::test]
async fn router_foundry_identity_override(
    #[case] auth: &str,
    #[case] request: &str,
    #[case] expected: &str,
) {
    let upstream = serve(reply("200 OK", &JSON, FOUNDRY), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: azure_ai/embed, api_base: http://{}, client_id: original-client, azure_scope: original-scope, {auth}}}",
        upstream.address
    );
    let mut state = installed(&list, &list);
    Arc::get_mut(&mut state).unwrap().azure_runtime.sources = Some(Arc::new(Issuer::default()));
    let _answer = post(routes(state), request, StatusCode::OK).await;
    check_tokens(vec![upstream.finish().unwrap()], &[expected]);
}

#[tokio::test]
async fn router_direct_foundry_key() {
    let upstream = serve(reply("200 OK", &JSON, FOUNDRY), Duration::ZERO).unwrap();
    let environment = BTreeMap::from([("AZURE_AI_API_KEY".to_owned(), "environment".to_owned())]);
    let body = format!(
        r#"{{"model":"azure_ai/embed","input":["hello"],"api_base":"http://{}/v1"}}"#,
        upstream.address
    );
    direct_embedding(environment, &body).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/embeddings HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer environment"));
}

#[rstest]
#[case::defaults("", false)]
#[case::deployment_mock("mock_response: [0.1]", false)]
#[case::deployment_client("", true)]
#[tokio::test]
async fn router_direct_embedding_ignores_colliding_startup_id(
    #[case] mock: &str,
    #[case] mock_client: bool,
) {
    let upstream = serve(reply("200 OK", &JSON, EMBEDDING.answer), Duration::ZERO).unwrap();
    let state = colliding_startup(mock, mock_client);
    assert!(state.shared.router.get().is_none());
    let chat = Arc::clone(&state.executor);
    let app = embedding_routes(chat, None, None, state.embedding_runtimes())
        .layer(Extension(Arc::clone(&state)));
    let body = format!(
        r#"{{"model":"{}","input":"hi","api_key":"direct-key","api_base":"http://{}/v1"}}"#,
        EMBEDDING.model, upstream.address
    );
    let response = app.oneshot(posted(EMBEDDING.path, &body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["model"], "text-embedding-3-small");
    assert!(payload.get("dimensions").is_none());
    assert!(sent.head.contains("Bearer direct-key"));
    assert!(!sent.head.contains("x-startup-only"));
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_returns_raw_model() {
    EMBEDDING.raw_model().await;
}

#[tokio::test]
async fn router_embedding_error_preserves_status_and_timeout() {
    let body = r#"{"error":{"message":"bad input","type":"invalid_request_error","param":"input","code":"invalid"}}"#;
    let upstream = serve(
        reply("422 Unprocessable Entity", &JSON, body),
        Duration::ZERO,
    )
    .unwrap();
    let (app, state, _) = routed_app(
        EMBEDDING.model,
        upstream.address,
        "      timeout: 30.0\nrouter_settings: {num_retries: 0}",
    )
    .await;
    let response = exchanged(app, posted(EMBEDDING.path, EMBEDDING.request), upstream).await;
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.body
    );
    let answer: JsonValue = serde_json::from_str(&response.body).unwrap();
    assert_eq!(answer["error"]["code"], "422");
    assert_eq!(response.headers["x-litellm-timeout"], "30.0");
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_unknown_model_uses_failure_hooks() {
    let extra = "general_settings: {include_call_id_in_error_body: true}";
    let (app, state, test) =
        routed_app(EMBEDDING.model, "127.0.0.1:1".parse().unwrap(), extra).await;
    test.hooks.set_headers(BTreeMap::from([(
        "x-hook".to_owned(),
        "checked".to_owned(),
    )]));
    let request = posted(
        EMBEDDING.path,
        &EMBEDDING.request.replace("routed", "unlisted"),
    );
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()["x-hook"], "checked");
    let id = response.headers()["x-litellm-call-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["error"]["litellm_call_id"], id);
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unlisted")
    );
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_forwards_embedding_provider_key() {
    let upstream = serve(reply("200 OK", &JSON, EMBEDDING.answer), Duration::ZERO).unwrap();
    let extra = "general_settings: {forward_llm_provider_auth_headers: true}";
    let (app, state, _) = routed_app(EMBEDDING.model, upstream.address, extra).await;
    let mut request = posted(EMBEDDING.path, EMBEDDING.request);
    let headers = request.headers_mut();
    headers.insert("x-litellm-api-key", HeaderValue::from_static("proxy-key"));
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer proxy-key"),
    );
    headers.insert("x-api-key", HeaderValue::from_static("provider-key"));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Bearer provider-key"));
    assert!(!sent.body.contains("provider-key"));
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_content_policy_fallback() {
    EMBEDDING
        .fallback(
            "dimensions",
            JsonValue::from(512_i64),
            &JsonValue::from(256_i64),
            "content_policy_fallbacks",
        )
        .await;
}

#[tokio::test]
async fn router_embedding_deadline() {
    let upstream = serve(
        reply("200 OK", &JSON, EMBEDDING.answer),
        Duration::from_secs(1),
    )
    .unwrap();
    let extra = "      timeout: 0.2\nrouter_settings: {num_retries: 0}";
    let (app, state, _) = routed_app(EMBEDDING.model, upstream.address, extra).await;
    let response = app
        .oneshot(posted(EMBEDDING.path, EMBEDDING.request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(response.headers()["x-litellm-timeout"], "0.2");
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["error"]["type"], "invalid_request_error");
    assert_eq!(answer["error"]["code"], "408");
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_marengo_fallback_options() {
    let first = serve(
        reply("500 Internal Server Error", &JSON, BROKEN),
        Duration::ZERO,
    )
    .unwrap();
    let body = r#"{"invocationArn":"arn:aws:bedrock:eu-west-1:123456789012:async-invoke/abc"}"#;
    let backup = serve(reply("200 OK", &JSON, body), Duration::ZERO).unwrap();
    let extra = format!(
        "  - model_name: backup\n    litellm_params: {{model: 'bedrock/async_invoke/twelvelabs.marengo-embed-2-7-v1:0', api_base: 'http://{}', {AWS}}}\nrouter_settings:\n  num_retries: 0\n  fallbacks: [{{routed: [{{model: backup, textTruncate: none, model_id: backup-target, output_s3_uri: 's3://bucket/fallback'}}]}}]",
        backup.address
    );
    let (app, state, _) = routed_app(EMBEDDING.model, first.address, &extra).await;
    let response = exchanged(app, posted(EMBEDDING.path, EMBEDDING.request), backup).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.headers["x-litellm-attempted-fallbacks"], "1");
    assert!(first.finish().unwrap().body.contains("input"));
    let sent: JsonValue = serde_json::from_str(&response.sent).unwrap();
    assert_eq!(sent["modelId"], "backup-target");
    assert_eq!(
        sent["outputDataConfig"]["s3OutputDataConfig"]["s3Uri"],
        "s3://bucket/fallback"
    );
    assert_eq!(sent["modelInput"]["textTruncate"], "none");
    drain_tasks(&state).await;
}
