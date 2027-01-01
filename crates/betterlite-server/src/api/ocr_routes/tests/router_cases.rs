#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Sent;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use tokio::task::JoinSet;

use super::{DOCUMENT, MULTIPART, OK, input, send};
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

// one mistral OCR deployment whose router retries once without waiting
fn retrying(base: &str) -> Arc<ServerState> {
    installed(&format!(
        "model_list:\n  - model_name: scan\n    litellm_params: {{model: mistral/mistral-ocr-latest, api_key: deployed, api_base: '{base}/v1'}}\n"
    ))
}

fn installed(models: &str) -> Arc<ServerState> {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}\n{models}router_settings: {{num_retries: 1, retry_after: 0}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let (executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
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
    let request = input("/v1/ocr", "application/json", DOCUMENT);
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(body["model"], "scan");
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    assert_eq!(finished(serving).await.unwrap().len(), 2);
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
    let app = installed(&format!(
        "model_list:\n  - model_name: parse-group\n    litellm_params: {{model: parse, custom_llm_provider: cohere, api_key: deployed, api_base: 'http://{}'}}\n",
        serving.address
    ));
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
