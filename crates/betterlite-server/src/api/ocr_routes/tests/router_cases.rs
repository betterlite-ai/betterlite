#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Sent;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_server_base::auth_context::testing::master_caller;
use indexmap::IndexMap;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{DOCUMENT, MULTIPART, OK, input, send};
use crate::api::ocr_routes::{Pipeline, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use crate::state::shared::SharedCli;

const RETRY_ONCE: &str = "num_retries: 1, retry_after: 0";

// one mistral OCR deployment named scan on this base, with a stable deployment id
fn scan_model(base: &str) -> String {
    format!(
        "model_list:\n  - model_name: scan\n    litellm_params: {{model: mistral/mistral-ocr-latest, api_key: deployed, api_base: '{base}/v1'}}\n    model_info: {{id: scan-deployment}}\n"
    )
}

// the scan deployment behind a router that retries once without waiting
fn retrying(base: &str) -> Arc<ServerState> {
    installed(&scan_model(base), RETRY_ONCE, SharedCli::default())
}

// cli holds litellm --model and --api_base, which the pre-call writes into every request's data
fn configured(models: &str, router: &str, cli: SharedCli) -> (Config, ServerState) {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}\n{models}router_settings: {{{router}}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.cli = cli;
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    (config, server)
}

fn installed(models: &str, router: &str, cli: SharedCli) -> Arc<ServerState> {
    let (config, server) = configured(models, router, cli);
    let construction = RouterConstruction::default();
    let handle = &server.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    Arc::new(server)
}

// the call id and the deployment id of every failure event the registry hands this logger
#[derive(Default)]
struct FailedAttempts(Mutex<Vec<(Option<String>, Option<String>)>>);

#[async_trait]
impl CallbackLogger for FailedAttempts {
    fn callback_name(&self) -> &'static str {
        "failed_attempts"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let attempt = (payload.litellm_call_id.clone(), payload.model_id.clone());
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(attempt);
        Ok(())
    }
}

fn record_attempts(state: &ServerState) -> Arc<FailedAttempts> {
    let seen = Arc::new(FailedAttempts::default());
    let sink: Arc<dyn CallbackLogger> = Arc::<FailedAttempts>::clone(&seen);
    let identity = CallbackIdentity {
        class_name: "FailedAttempts".to_owned(),
        attributes: IndexMap::new(),
    };
    let registered = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .register(identity, CallbackSink::Logger(sink), CallbackList::Failure);
    assert_eq!(registered, Registration::Registered);
    seen
}

// registers the reader agent under this id and sends the data as a key that may use only the agent named allowed
async fn as_reader_agent(
    app: &Arc<ServerState>,
    agent_id: &str,
    url: &str,
    data: &str,
) -> Response {
    let row = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"reader","agent_card_params":{{"url":"{url}"}}}}"#
    );
    let registry = &app.shared.agents.registry;
    registry.register_agent(serde_json::from_str::<AgentResponse>(&row).unwrap());
    let mut request = input("/v1/ocr", "application/json", data);
    let grants = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["allowed"]}}"#;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(grants).unwrap()));
    request.extensions_mut().insert(master_caller());
    request.extensions_mut().insert(key.unwrap());
    let pipeline = Pipeline {
        step: pre_call_step(app),
        server: Arc::clone(app),
    };
    mount(pipeline).oneshot(request).await.unwrap()
}

fn failing_then_ok() -> Serving<Vec<Sent>> {
    let headers = [("content-type", "application/json")];
    serve_each(vec![
        reply("500 Internal Server Error", &headers, r#"{"error":"down"}"#),
        reply("200 OK", &headers, OK),
    ])
    .unwrap()
}

async fn finished<Answered>(serving: Serving<Answered>) -> Result<Answered, FixtureError>
where
    Answered: Send + 'static,
{
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || serving.finish());
    tasks.join_next().await.unwrap().unwrap()
}

#[tokio::test]
async fn router_retries_an_upstream_500_and_counts_the_retry() {
    let serving = failing_then_ok();
    let app = retrying(&format!("http://{}", serving.address));
    let seen = record_attempts(&app);
    let request = input("/v1/ocr", "application/json", DOCUMENT);
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(body["model"], "scan");
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    assert_eq!(finished(serving).await.unwrap().len(), 2);
    drain_tasks(&app).await;
    let failed = seen
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let attempt = (
        Some("scan-id".to_owned()),
        Some("scan-deployment".to_owned()),
    );
    assert_eq!(failed, vec![attempt]);
}

#[tokio::test]
async fn router_multipart_retry_sends_the_same_file_bytes_both_times() {
    let serving = failing_then_ok();
    let app = retrying(&format!("http://{}", serving.address));
    let form = concat!(
        "--report\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nscan\r\n",
        "--report\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.4\r\n--report--\r\n"
    );
    let request = input("/v1/ocr", MULTIPART, form);
    send(&app, request, StatusCode::OK).await;
    let sent = finished(serving).await.unwrap();
    let [first, second] = sent.as_slice() else {
        panic!("two attempts, got {}", sent.len());
    };
    assert_eq!(first.body, second.body);
    let body: JsonValue = serde_json::from_str(&first.body).unwrap();
    assert_eq!(
        body["document"]["document_url"],
        "data:application/pdf;base64,JVBERi0xLjQ="
    );
}

#[tokio::test]
async fn router_answers_not_found_for_a_model_no_deployment_names() {
    let serving = serve(reply("200 OK", &[], OK), Duration::ZERO).unwrap();
    let app = retrying(&format!("http://{}", serving.address));
    let data = DOCUMENT.replace("scan", "nobody");
    let request = input("/v1/ocr", "application/json", &data);
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(body["error"]["message"].as_str().unwrap().contains("/ocr"));
    assert!(finished(serving).await.is_err());
}

const COHERE: &str =
    r#"{"pages":[{"index":0,"markdown":{"content":"hello"}}],"meta":{"billed_units":{"pages":1}}}"#;

#[tokio::test]
async fn router_sends_an_unprefixed_model_with_its_configured_provider_to_that_provider() {
    let headers = [("content-type", "application/json")];
    let serving = serve(reply("200 OK", &headers, COHERE), Duration::ZERO).unwrap();
    let app = installed(
        &format!(
            "model_list:\n  - model_name: parse-group\n    litellm_params: {{model: parse, custom_llm_provider: cohere, api_key: deployed, api_base: 'http://{}'}}\n",
            serving.address
        ),
        RETRY_ONCE,
        SharedCli::default(),
    );
    let data = r#"{"model":"parse-group","document":{"type":"image_url","image_url":"data:image/png;base64,YWJj"}}"#;
    let request = input("/v1/ocr", "application/json", data);
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body["pages"][0]["markdown"], "hello");
    let sent = finished(serving).await.unwrap();
    assert!(sent.line.starts_with("POST /v2/parse "), "{}", sent.line);
}

#[tokio::test]
async fn router_answers_bad_request_for_an_unregistered_agent_model() {
    let serving = serve(reply("200 OK", &[], OK), Duration::ZERO).unwrap();
    let app = retrying(&format!("http://{}", serving.address));
    let data = DOCUMENT.replace("scan", "a2a/missing");
    let request = input("/v1/ocr", "application/json", &data);
    send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(finished(serving).await.is_err());
}

#[tokio::test]
async fn router_refuses_an_agent_the_key_may_not_use_and_reaches_no_upstream() {
    let serving = serve(reply("200 OK", &[], OK), Duration::ZERO).unwrap();
    let agent = serve(reply("200 OK", &[], OK), Duration::ZERO).unwrap();
    let app = retrying(&format!("http://{}", serving.address));
    let url = format!("http://{}/agent", agent.address);
    let data = DOCUMENT.replace("scan", "a2a/reader");
    let response = as_reader_agent(&app, "denied", &url, &data).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(finished(serving).await.is_err());
    assert!(finished(agent).await.is_err());
}

#[tokio::test]
async fn router_sends_an_allowed_agent_call_to_the_agent_url_and_not_the_deployment() {
    let headers = [("content-type", "application/json")];
    let serving = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let agent = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let app = retrying(&format!("http://{}", serving.address));
    // no deployment row names the agent model, so the Mistral call takes the server's own key
    let mut secrets = app.shared.live_secrets.environment.lock().await;
    secrets.insert("MISTRAL_API_KEY".to_owned(), "sk-agent".to_owned());
    drop(secrets);
    let url = format!("http://{}/agent", agent.address);
    let data = DOCUMENT.replace(
        r#""model":"scan""#,
        r#""model":"a2a/reader","custom_llm_provider":"mistral""#,
    );
    let response = as_reader_agent(&app, "allowed", &url, &data).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = finished(agent).await.unwrap();
    assert!(sent.line.starts_with("POST /agent/"), "{}", sent.line);
    assert!(sent.head.to_ascii_lowercase().contains("bearer sk-agent"));
    assert!(finished(serving).await.is_err());
}

#[tokio::test]
async fn router_takes_the_context_window_fallback_for_a_cohere_row_with_an_empty_provider() {
    let headers = [("content-type", "application/json")];
    let too_long = r#"{"message":"too many tokens"}"#;
    let parse = serve(reply("400 Bad Request", &headers, too_long), Duration::ZERO).unwrap();
    let scan = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let models = format!(
        "{}  - model_name: parse-group\n    litellm_params: {{model: cohere/parse, custom_llm_provider: '', api_key: deployed, api_base: 'http://{}'}}\n",
        scan_model(&format!("http://{}", scan.address)),
        parse.address
    );
    let router =
        "num_retries: 0, retry_after: 0, context_window_fallbacks: [{parse-group: [scan]}]";
    let app = installed(&models, router, SharedCli::default());
    let data = r#"{"model":"parse-group","document":{"type":"image_url","image_url":"data:image/png;base64,YWJj"}}"#;
    let request = input("/v1/ocr", "application/json", data);
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    let refused = finished(parse).await.unwrap();
    assert!(
        refused.line.starts_with("POST /v2/parse "),
        "{}",
        refused.line
    );
    let answered = finished(scan).await.unwrap();
    assert!(
        answered.line.starts_with("POST /v1/ocr "),
        "{}",
        answered.line
    );
}

#[tokio::test]
async fn router_sends_the_cli_api_base_in_place_of_the_deployment_base() {
    let headers = [("content-type", "application/json")];
    let deployed_base = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let cli_base = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let mut cli = SharedCli::default();
    cli.cli_overrides.api_base = Some(format!("http://{}/v1", cli_base.address));
    let app = installed(
        &scan_model(&format!("http://{}", deployed_base.address)),
        RETRY_ONCE,
        cli,
    );
    let request = input("/v1/ocr", "application/json", DOCUMENT);
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    let sent = finished(cli_base).await.unwrap();
    assert!(sent.line.starts_with("POST /v1/ocr "), "{}", sent.line);
    assert!(sent.head.to_ascii_lowercase().contains("bearer deployed"));
    assert!(finished(deployed_base).await.is_err());
}

#[tokio::test]
async fn a_direct_call_without_a_router_sends_the_cli_api_base() {
    let headers = [("content-type", "application/json")];
    let configured_base = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let cli_base = serve(reply("200 OK", &headers, OK), Duration::ZERO).unwrap();
    let mut cli = SharedCli::default();
    cli.user_model = Some("scan".to_owned());
    cli.cli_overrides.api_base = Some(format!("http://{}/v1", cli_base.address));
    let models = scan_model(&format!("http://{}", configured_base.address));
    let (_, server) = configured(&models, RETRY_ONCE, cli);
    let app = Arc::new(server);
    assert!(app.shared.router.get().is_none());
    let request = input("/v1/ocr", "application/json", DOCUMENT);
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    let sent = finished(cli_base).await.unwrap();
    assert!(sent.line.starts_with("POST /v1/ocr "), "{}", sent.line);
    assert!(sent.head.to_ascii_lowercase().contains("bearer deployed"));
    assert!(finished(configured_base).await.is_err());
}
