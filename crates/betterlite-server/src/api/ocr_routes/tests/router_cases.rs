#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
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
use betterlite_server_base::auth_context::testing::master_caller;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{DOCUMENT, MULTIPART, OK, input, send};
use crate::api::ocr_routes::{Pipeline, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use crate::state::shared::SharedCli;

// one mistral OCR deployment named scan on this base
fn scan_model(base: &str) -> String {
    format!(
        "model_list:\n  - model_name: scan\n    litellm_params: {{model: mistral/mistral-ocr-latest, api_key: deployed, api_base: '{base}/v1'}}\n"
    )
}

// the scan deployment behind a router that retries once without waiting
fn retrying(base: &str) -> Arc<ServerState> {
    installed(&scan_model(base), SharedCli::default())
}

// cli holds litellm --model and --api_base, which the pre-call writes into every request's data
fn configured(models: &str, cli: SharedCli) -> (Config, ServerState) {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}\n{models}router_settings: {{num_retries: 1, retry_after: 0}}\n"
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

fn installed(models: &str, cli: SharedCli) -> Arc<ServerState> {
    let (config, server) = configured(models, cli);
    let construction = RouterConstruction::default();
    let handle = &server.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    Arc::new(server)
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
    let seen = record_failures(&app);
    let request = input("/v1/ocr", "application/json", DOCUMENT);
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(body["model"], "scan");
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    assert_eq!(finished(serving).await.unwrap().len(), 2);
    drain_tasks(&app).await;
    assert_eq!(seen.call_ids(), vec![Some("scan-id".to_owned())]);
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
    let row = format!(
        r#"{{"agent_id":"denied","agent_name":"reader","agent_card_params":{{"url":"http://{}/agent"}}}}"#,
        agent.address
    );
    let registry = &app.shared.agents.registry;
    registry.register_agent(serde_json::from_str::<AgentResponse>(&row).unwrap());
    let data = DOCUMENT.replace("scan", "a2a/reader");
    let mut request = input("/v1/ocr", "application/json", &data);
    let grants = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["allowed"]}}"#;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(grants).unwrap()));
    request.extensions_mut().insert(master_caller());
    request.extensions_mut().insert(key.unwrap());
    let pipeline = Pipeline {
        step: pre_call_step(&app),
        server: Arc::clone(&app),
    };
    let response = mount(pipeline).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(finished(serving).await.is_err());
    assert!(finished(agent).await.is_err());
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
    let (_, server) = configured(&models, cli);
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
