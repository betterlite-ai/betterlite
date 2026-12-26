#![cfg(test)]

use crate::completion::ports::SystemClock;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, GenericStream as _};
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_sdk::router_call_types::ports::Assistants as _;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::BatchAnswers;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;
use rstest::rstest;

use super::request::{Call, Request, Routed};
use super::wiring::AssistantCalls;
use super::{Error, PassthroughBody, Relay, batch_json, provider, register};
use crate::completion::setup::outbound_client;

#[rstest]
#[case::embedding("embedding", r#"{"model":"m","input":[]}"#, Call::Embedding("m".to_owned(), Json::List(Vec::new())))]
#[case::async_embedding("aembedding", r#"{"model":"m","input":"a"}"#, Call::Aembedding("m".to_owned(), Json::Text("a".to_owned())))]
#[case::image("image_generation", r#"{"model":"m","prompt":"cat"}"#, Call::Image("m".to_owned(), "cat".to_owned()))]
#[case::async_image("aimage_generation", r#"{"model":"m","prompt":""}"#, Call::Aimage("m".to_owned(), String::new()))]
#[case::text("text_completion", r#"{"model":"m","prompt":"p"}"#, Call::Text("m".to_owned(), "p".to_owned()))]
#[case::async_text("atext_completion", r#"{"model":"m","prompt":"p"}"#, Call::Atext("m".to_owned(), "p".to_owned()))]
#[case::transcribe("atranscription", r#"{"model":"m","file":"AA=="}"#, Call::Transcribe("m".to_owned(), Json::Text("AA==".to_owned())))]
#[case::speech("aspeech", r#"{"model":"m","input":"hi","voice":"v"}"#, Call::Speech("m".to_owned(),"hi".to_owned(),Some("v".to_owned())))]
#[case::no_voice("aspeech", r#"{"model":"m","input":"","voice":null}"#, Call::Speech("m".to_owned(),String::new(),None))]
#[case::rerank("arerank", r#"{"model":"m"}"#, Call::Rerank("m".to_owned()))]
#[case::adapter("aadapter_completion", r#"{"model":"m","adapter_id":"a"}"#, Call::Adapter("m".to_owned(),"a".to_owned()))]
#[case::chat("abatch_completion", r#"{"models":["m"],"messages":[]}"#, Call::Routed(Routed::Chat(vec!["m".to_owned()],Json::List(Vec::new()))))]
#[case::file("acreate_file", r#"{"model":"m"}"#, Call::Routed(Routed::Batch(BatchCall::File,"m".to_owned())))]
#[case::create("acreate_batch", r#"{"model":"m"}"#, Call::Routed(Routed::Batch(BatchCall::Create,"m".to_owned())))]
#[case::cancel("acancel_batch", r#"{"model":"m"}"#, Call::Routed(Routed::Batch(BatchCall::Cancel,"m".to_owned())))]
#[case::retrieve("aretrieve_batch", "{}", Call::Routed(Routed::Retrieve(None)))]
#[case::group("aretrieve_batch", r#"{"model":"m"}"#, Call::Routed(Routed::Retrieve(Some("m".to_owned()))))]
#[case::vector(
    "avector_store_create",
    r#"{"model":null}"#,
    Call::Routed(Routed::Vector(None))
)]
#[case::list("alist_batches", r#"{"model":"m"}"#, Call::Routed(Routed::List("m".to_owned())))]
fn endpoint_arguments(#[case] name: &str, #[case] text: &str, #[case] expected: Call) {
    let request = Request::parse(name, text).unwrap();
    assert_eq!(request.call, expected);
    assert!(request.args.is_empty());
}

#[rstest]
#[case::invalid("embedding", "{", "JSON")]
#[case::array("moderation", "[]", "request")]
#[case::model("aembedding", r#"{"model":3}"#, "model")]
#[case::missing("arerank", "{}", "model")]
#[case::input("aembedding", r#"{"model":"m","input":null}"#, "input")]
#[case::bad_input("embedding", r#"{"model":"m","input":true}"#, "input")]
#[case::voice("aspeech", r#"{"model":"m","input":"s","voice":[]}"#, "voice")]
#[case::models("abatch_completion", r#"{"models":[1],"messages":[]}"#, "models")]
#[case::messages("abatch_completion", r#"{"models":[],"messages":1}"#, "messages")]
#[case::prompt("image_generation", r#"{"model":"m"}"#, "prompt")]
fn endpoint_bad_fields(#[case] name: &str, #[case] text: &str, #[case] field: &str) {
    let error = Request::parse(name, text).unwrap_err();
    assert!(error.to_string().contains(field), "{error}");
}

#[test]
fn endpoint_generic() {
    let text = r#"{"model":"m","input":"safe","stream":false}"#;
    let request = Request::parse("moderation", text).unwrap();
    assert_eq!(
        request.call,
        Call::Routed(Routed::Factory(RouterCallType::Moderation))
    );
    assert_eq!(
        request.args,
        serde_json::from_str::<RequestMap>(text).unwrap()
    );
    let error = Request::parse("not_an_endpoint", "{}").unwrap_err();
    assert!(
        matches!(error, Error::Call(GenericError::UnknownCallType(name)) if name == "not_an_endpoint")
    );
}

#[test]
fn endpoint_batches() {
    let body = || Ok(AsyncAnswer::Response(Box::new(Json::Bool(true))));
    let single = BatchAnswers::Single(vec![body()]);
    assert_eq!(
        batch_json(single).unwrap(),
        Json::List(vec![Json::Bool(true)])
    );
    let failure = Err(GenericError::UnknownCallType("missing".to_owned()));
    let grouped = BatchAnswers::Grouped(vec![vec![failure], vec![body()]]);
    let Json::List(groups) = batch_json(grouped).unwrap() else {
        panic!("expected groups")
    };
    assert_eq!(groups.last(), Some(&Json::List(vec![Json::Bool(true)])));
    let Some(Json::List(errors)) = groups.first() else {
        panic!("expected a list")
    };
    let Some(Json::Object(item)) = errors.first() else {
        panic!("expected a batch error")
    };
    assert_eq!(item.get("error"), Some(&Json::Bool(true)));
    assert_eq!(item.get("type"), Some(&Json::Text("ValueError".to_owned())));
}

fn registry() -> GenericExecutors {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let clock = Arc::new(SystemClock::new());
    let entries = provider::entries(&client, clock, BTreeMap::new()).unwrap();
    GenericExecutors::new(entries).unwrap()
}

fn dispatch(name: &str, args: RequestMap) -> Result<GenericOutcome, GenericError> {
    let request = GenericRequest {
        call_type: name.to_owned(),
        args,
        logging: None,
        caller: None,
    };
    get_runtime().block_on(registry().executor(name)?.call(request))
}

fn failure(name: &str, args: RequestMap) -> GenericError {
    let Err(error) = dispatch(name, args) else {
        panic!("expected endpoint failure")
    };
    error
}

const EMBEDDING: &str = r#"{"object":"list","model":"small","data":[{"index":0,"object":"embedding","embedding":[0.1]}],"usage":{"prompt_tokens":2,"total_tokens":2}}"#;
const IMAGE: &str =
    r#"{"created":1700000000,"data":[{"url":"https://example.test/generated.png"}]}"#;
const MODERATION: &str = r#"{"id":"mod-1","model":"omni-moderation-latest","results":[]}"#;
#[rstest]
#[case::embed(
    "embedding",
    r#"{"model":"openai/small","input":["hi"],"dimensions":1}"#,
    EMBEDDING,
    "POST /v1/embeddings",
    "dimensions"
)]
#[case::aembed(
    "aembedding",
    r#"{"model":"openai/small","input":["hi"]}"#,
    EMBEDDING,
    "POST /v1/embeddings",
    "input"
)]
#[case::image(
    "image_generation",
    r#"{"model":"openai/dall-e-3","prompt":"cat","size":"1024x1024"}"#,
    IMAGE,
    "POST /v1/images/generations",
    "size"
)]
#[case::aimage(
    "aimage_generation",
    r#"{"model":"openai/dall-e-3","prompt":"cat","extra_body":{"note":"test"}}"#,
    IMAGE,
    "POST /v1/images/generations",
    "note"
)]
#[case::moderation(
    "moderation",
    r#"{"model":"openai/omni-moderation-latest","input":"hello"}"#,
    MODERATION,
    "POST /v1/moderations",
    "input"
)]
#[case::extra(
    "aembedding",
    r#"{"model":"openai/small","input":["hi"],"extra_body":{"note":"kept","dimensions":2},"dimensions":1,"input_type":"query","organization":"org-test","timeout":8,"optional":null}"#,
    EMBEDDING,
    "POST /v1/embeddings",
    "note"
)]
fn endpoint_transport(
    #[case] name: &str,
    #[case] args: &str,
    #[case] response: &str,
    #[case] path: &str,
    #[case] key: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], response),
        Duration::ZERO,
    )
    .unwrap();
    let mut fields: RequestMap = serde_json::from_str(args).unwrap();
    fields.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    let base = Json::Text(format!("http://{}/v1", server.address));
    fields.insert("api_base".to_owned(), base.clone());
    fields.insert(
        "litellm_metadata".to_owned(),
        Json::Text("private".to_owned()),
    );
    let info = serde_json::from_str(r#"{"id":"east"}"#).unwrap();
    fields.insert("model_info".to_owned(), info);
    let GenericOutcome::Json(Json::Object(answer)) = dispatch(name, fields).unwrap() else {
        panic!("expected an object")
    };
    check_hidden(&answer, &base);
    let request = server.finish().unwrap();
    assert!(request.line.starts_with(path), "{}", request.line);
    assert!(request.head.contains("Bearer sk-test"));
    assert!(request.body.contains(key));
    assert!(!request.body.contains("sk-test"));
    assert!(!request.body.contains("private"));
    assert!(!request.body.contains("extra_body"));
    if name == "aembedding" && key == "note" {
        check_embedding_fields(&request.body);
    }
}

fn check_embedding_fields(body: &str) {
    let data: RequestMap = serde_json::from_str(body).unwrap();
    assert_eq!(data.get("note"), Some(&Json::Text("kept".to_owned())));
    for field in [
        "optional",
        "organization",
        "timeout",
        "model_info",
        "api_base",
    ] {
        assert!(!data.contains_key(field), "{field}");
    }
    assert_eq!(
        data.get("input_type"),
        Some(&Json::Text("query".to_owned()))
    );
    assert_eq!(
        data.get("dimensions"),
        Some(&serde_json::from_str::<Json>("1").unwrap())
    );
}

#[rstest]
#[case::headers("embedding", "extra_headers")]
#[case::query("aembedding", "extra_query")]
#[case::moderation_headers("moderation", "headers")]
#[case::moderation("moderation", "extra_body")]
#[case::unknown("moderation", "unhandled")]
fn endpoint_unsupported_parameter(#[case] name: &str, #[case] key: &str) {
    let mut args: RequestMap =
        serde_json::from_str(r#"{"model":"openai/small","input":"hi"}"#).unwrap();
    args.insert(key.to_owned(), Json::Object(RequestMap::new()));
    let error = failure(name, args);
    assert!(error.to_string().contains(key), "{error}");
}

fn check_hidden(answer: &RequestMap, base: &Json) {
    let Some(Json::Object(hidden)) = answer.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    assert_eq!(hidden.get("api_base"), Some(base));
    assert_eq!(
        hidden.get("additional_headers"),
        Some(&Json::Object(RequestMap::new()))
    );
}

#[rstest]
#[case::absent("absent")]
#[case::interaction("get_interaction")]
#[case::ocr("aocr")]
#[case::speech("aspeech")]
fn endpoint_registry_error(#[case] kind: &str) {
    let error = failure(kind, RequestMap::new());
    assert!(matches!(error, GenericError::UnknownCallType(name) if name == kind));
}

#[test]
fn endpoint_assistants() {
    let request = GenericRequest {
        call_type: "assistants".to_owned(),
        args: RequestMap::new(),
        logging: None,
        caller: None,
    };
    let answer = get_runtime().block_on(AssistantCalls.assistants(request));
    assert!(matches!(answer, Err(GenericError::UnknownCallType(name)) if name == "assistants"));
}

#[test]
fn endpoint_register() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "endpoints_test").unwrap();
        register(&module).unwrap();
        assert!(module.hasattr("NativeRouterEndpoints").unwrap());
    });
}

#[rstest]
#[case::allm_passthrough_route("allm_passthrough_route")]
#[case::aretrieve_batch("aretrieve_batch")]
#[case::vector_store_search("vector_store_search")]
#[case::avector_store_search("avector_store_search")]
#[case::text_completion("text_completion")]
#[case::atext_completion("atext_completion")]
#[case::aimage_edit("aimage_edit")]
#[case::aresponses("aresponses")]
#[case::responses("responses")]
#[case::acreate_container("acreate_container")]
#[case::list_containers("list_containers")]
#[case::alist_containers("alist_containers")]
#[case::aretrieve_container("aretrieve_container")]
#[case::retrieve_container("retrieve_container")]
#[case::create_container("create_container")]
#[case::adelete_container("adelete_container")]
#[case::delete_container("delete_container")]
#[case::alist_container_files("alist_container_files")]
#[case::aupload_container_file("aupload_container_file")]
fn endpoint_sdk_registry(#[case] name: &str) {
    registry().executor(name).unwrap();
}

#[test]
fn endpoint_passthrough() {
    let invalid = failure("allm_passthrough_route", RequestMap::new());
    assert!(invalid.to_string().contains("model"), "{invalid}");
}

#[test]
fn endpoint_relay() {
    let body = "p".repeat(1_usize << 20);
    let server = serve(reply("200 OK", &[], &body), Duration::ZERO).unwrap();
    let name = "allm_passthrough_route";
    let args = format!(
        r#"{{"model":"vllm/my-model","api_base":"http://{}/v1","method":"POST","endpoint":"chat/completions","custom_llm_provider":"vllm","json":{{"stream":true}}}}"#,
        server.address
    );
    let GenericOutcome::Http(response) =
        dispatch(name, serde_json::from_str(&args).unwrap()).unwrap()
    else {
        panic!("expected an HTTP reply")
    };
    let PassthroughBody::Stream(mut stream) = response.body else {
        panic!("expected a stream")
    };
    stream
        .hidden_params
        .insert("key".to_owned(), Json::Bool(true));
    check_stream(Relay::Http(stream), body.len());
    server.finish().unwrap();
}

fn check_stream(mut relay: Relay, full_length: usize) {
    assert_eq!(relay.hidden_params().get("key"), Some(&Json::Bool(true)));
    assert!(!relay.has_buffered_provider_output());
    assert!(relay.chunks().is_none());
    assert!(relay.messages().is_none());
    assert!(relay.model().is_none());
    let first = get_runtime().block_on(relay.next_chunk()).unwrap().unwrap();
    assert!(!first.is_empty());
    assert!(first.len() < full_length);
    assert!(first.iter().all(|byte| *byte == b'p'));
    get_runtime().block_on(relay.close());
    assert!(
        get_runtime()
            .block_on(relay.next_chunk())
            .unwrap()
            .is_none()
    );
}

#[test]
fn endpoint_invalid_target() {
    let args = serde_json::from_str(r#"{"model":true}"#).unwrap();
    let error = failure("embedding", args);
    assert!(error.to_string().contains("router endpoint request failed"));
}
