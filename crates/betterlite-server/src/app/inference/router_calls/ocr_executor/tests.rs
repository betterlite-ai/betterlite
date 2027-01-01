#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};

use tokio::task::JoinSet;

use crate::app::inference::router_calls::router_calls;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const OK: &str =
    r#"{"pages":[{"index":0,"markdown":"Answer"}],"usage_info":{"pages_processed":1}}"#;
const MODELS: &str = "model_list: [{model_name: scan, litellm_params: {model: mistral/mistral-ocr-latest, api_key: sk-deployed, api_base: 'http://127.0.0.1:1/v1'}}]\n";

fn state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MODELS)
    .unwrap();
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    let handle = &state.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    state
}

fn request(document: Json, credentials: &[(&str, &str)]) -> GenericRequest {
    let mut args = RequestMap::new();
    args.insert(
        "model".to_owned(),
        Json::Text("mistral/mistral-ocr-latest".to_owned()),
    );
    args.insert("document".to_owned(), document);
    for (name, value) in credentials {
        args.insert((*name).to_owned(), Json::Text((*value).to_owned()));
    }
    GenericRequest {
        call_type: "aocr".to_owned(),
        args,
        logging: None,
        caller: None,
    }
}

fn document(fields: &[(&str, &str)]) -> Json {
    let mut object = BTreeMap::new();
    for (name, value) in fields {
        object.insert((*name).to_owned(), Json::Text((*value).to_owned()));
    }
    Json::Object(object.into_iter().collect())
}

async fn finished(serving: Serving) -> Request {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || serving.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

#[tokio::test]
async fn ocr_executor_uses_the_api_key_and_api_base_of_the_merged_arguments() {
    let mock = serve(
        reply("200 OK", &[("content-type", "application/json")], OK),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}/v1", mock.address);
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("aocr").unwrap();
    let inline = document(&[
        ("type", "document_url"),
        ("document_url", "https://example.org/a.pdf"),
    ]);
    let credentials = [("api_key", "sk-picked"), ("api_base", base.as_str())];
    let outcome = executor.call(request(inline, &credentials)).await.unwrap();
    let GenericOutcome::Json(Json::Object(body)) = outcome else {
        panic!("an OCR call answers a JSON object");
    };
    assert!(body.contains_key("pages"));
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        panic!("the answer carries its hidden params");
    };
    assert_eq!(hidden.get("api_base"), Some(&Json::Text(base)));
    let sent = finished(mock).await;
    assert!(sent.line.starts_with("POST /v1/ocr "), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.contains("authorization: bearer sk-picked"),
        "{}",
        sent.head
    );
}

#[tokio::test]
async fn ocr_executor_answers_the_handoffs_500_for_a_missing_upload() {
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("aocr").unwrap();
    let upload = document(&[("type", "file"), ("file", "gone:0")]);
    let Err(error) = executor.call(request(upload, &[])).await else {
        panic!("a missing upload fails the call");
    };
    let message = "missing upload for the requested file";
    assert!(error.to_string().contains(message), "{error}");
    assert_eq!(error.class().metadata().status_code, 500);
}

const COHERE: &str =
    r#"{"pages":[{"index":0,"markdown":{"content":"hello"}}],"meta":{"billed_units":{"pages":1}}}"#;

#[tokio::test]
async fn ocr_executor_passes_the_explicit_provider_for_an_unprefixed_model() {
    let mock = serve(
        reply("200 OK", &[("content-type", "application/json")], COHERE),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", mock.address);
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("aocr").unwrap();
    let image = document(&[
        ("type", "image_url"),
        ("image_url", "data:image/png;base64,YWJj"),
    ]);
    let credentials = [("api_key", "sk-picked"), ("api_base", base.as_str())];
    let mut call = request(image, &credentials);
    call.args
        .insert("model".to_owned(), Json::Text("parse".to_owned()));
    let provider = Json::Text("cohere".to_owned());
    call.args.insert("custom_llm_provider".to_owned(), provider);
    executor.call(call).await.unwrap();
    assert!(finished(mock).await.line.starts_with("POST /v2/parse "));
}

#[tokio::test]
async fn ocr_executor_maps_an_unprefixed_model_failure_as_the_default_mistral_provider() {
    let failing = reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        r#"{"error":"down"}"#,
    );
    let mock = serve(failing, Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", mock.address);
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("aocr").unwrap();
    let inline = document(&[
        ("type", "document_url"),
        ("document_url", "https://example.org/a.pdf"),
    ]);
    let credentials = [("api_key", "sk-picked"), ("api_base", base.as_str())];
    let mut call = request(inline, &credentials);
    let unprefixed = Json::Text("mistral-ocr-latest".to_owned());
    call.args.insert("model".to_owned(), unprefixed);
    let Err(error) = executor.call(call).await else {
        panic!("the provider's 500 fails the call");
    };
    let metadata = error.class().metadata();
    assert_eq!(metadata.provider.as_deref(), Some("mistral"), "{error}");
    assert!(finished(mock).await.line.starts_with("POST /v1/ocr "));
}

#[tokio::test]
async fn ocr_executor_maps_a_failure_by_the_provider_its_request_resolved() {
    let failing = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        r#"{"message":"too many tokens"}"#,
    );
    let mock = serve(failing, Duration::ZERO).unwrap();
    let base = format!("http://{}", mock.address);
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("aocr").unwrap();
    let image = document(&[
        ("type", "image_url"),
        ("image_url", "data:image/png;base64,YWJj"),
    ]);
    let credentials = [("api_key", "sk-picked"), ("api_base", base.as_str())];
    let mut call = request(image, &credentials);
    call.args
        .insert("model".to_owned(), Json::Text("cohere/parse".to_owned()));
    let empty = Json::Text(String::new());
    call.args.insert("custom_llm_provider".to_owned(), empty);
    let Err(error) = executor.call(call).await else {
        panic!("the provider's 400 fails the call");
    };
    let class = error.class();
    assert!(
        matches!(class, ErrorClass::ContextWindowExceeded(_)),
        "{class:?}"
    );
    assert_eq!(class.metadata().provider.as_deref(), Some("cohere"));
    assert!(finished(mock).await.line.starts_with("POST /v2/parse "));
}

#[tokio::test]
async fn ocr_executor_names_the_model_prefix_for_a_failure_before_its_request() {
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("aocr").unwrap();
    let mut call = request(Json::Null, &[]);
    call.args.shift_remove("document");
    call.args
        .insert("model".to_owned(), Json::Text("cohere/parse".to_owned()));
    let empty = Json::Text(String::new());
    call.args.insert("custom_llm_provider".to_owned(), empty);
    let Err(error) = executor.call(call).await else {
        panic!("a call without a document fails");
    };
    let metadata = error.class().metadata();
    assert_eq!(metadata.provider.as_deref(), Some("cohere"), "{error}");
}
