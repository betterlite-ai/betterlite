#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_sdk::router_call_types::ports::Assistants as _;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::BatchAnswers;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;
use rstest::rstest;

use super::request::{Call, Request, Routed};
use super::wiring::AssistantCalls;
use super::{Error, batch_json, provider, register};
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

fn dispatch(name: &str, args: RequestMap) -> Result<Json, GenericError> {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let registry = GenericExecutors::new(provider::entries(&client)).unwrap();
    let request = GenericRequest {
        call_type: name.to_owned(),
        args,
        logging: None,
        caller: None,
    };
    let result = get_runtime().block_on(registry.executor(name)?.call(request))?;
    let GenericOutcome::Json(body) = result else {
        panic!("expected a JSON response")
    };
    Ok(body)
}

const EMBEDDING: &str = r#"{"object":"list","model":"small","data":[{"index":0,"object":"embedding","embedding":[0.1]}],"usage":{"prompt_tokens":2,"total_tokens":2}}"#;
const IMAGE: &str =
    r#"{"created":1700000000,"data":[{"url":"https://example.test/generated.png"}]}"#;
const MODERATION: &str = r#"{"id":"mod-1","model":"omni-moderation-latest","results":[]}"#;
const SEARCH: &str =
    r#"{"object":"vector_store.search_results.page","search_query":"sample","data":[]}"#;
const BATCH: &str = r#"{"id":"batch-1","completion_window":"24h","created_at":1700000000,"endpoint":"/v1/chat/completions","input_file_id":"file-1","object":"batch","status":"in_progress"}"#;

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
#[case::retrieve(
    "aretrieve_batch",
    r#"{"batch_id":"batch-1"}"#,
    BATCH,
    "GET /v1/batches/batch-1",
    ""
)]
#[case::search(
    "avector_store_search",
    r#"{"vector_store_id":"vs","query":"sample","max_num_results":4}"#,
    SEARCH,
    "POST /v1/vector_stores/vs/search",
    "max_num_results"
)]
#[case::sync_search(
    "vector_store_search",
    r#"{"vector_store_id":"vs","query":"sample"}"#,
    SEARCH,
    "POST /v1/vector_stores/vs/search",
    "query"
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
    fields.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    fields.insert(
        "litellm_metadata".to_owned(),
        Json::Text("private".to_owned()),
    );
    let info = serde_json::from_str(r#"{"id":"east"}"#).unwrap();
    fields.insert("model_info".to_owned(), info);
    let Json::Object(answer) = dispatch(name, fields).unwrap() else {
        panic!("expected an object")
    };
    let expected = serde_json::from_str::<Json>(r#"{"model_id":"east"}"#).unwrap();
    assert_eq!(answer.get("_hidden_params"), Some(&expected));
    let request = server.finish().unwrap();
    assert!(request.line.starts_with(path), "{}", request.line);
    assert!(request.head.contains("Bearer sk-test"));
    assert!(request.body.contains(key));
    assert!(!request.body.contains("sk-test"));
    assert!(!request.body.contains("private"));
}

#[test]
fn endpoint_registry_error() {
    let error = dispatch("absent", RequestMap::new()).unwrap_err();
    assert!(matches!(error, GenericError::UnknownCallType(name) if name == "absent"));
    let invalid = dispatch("aretrieve_batch", RequestMap::new()).unwrap_err();
    assert!(invalid.to_string().contains("batch_id"));
}

#[test]
fn endpoint_vector_error() {
    let server = serve(reply("400 Bad Request", &[], "{}"), Duration::ZERO).unwrap();
    let mut args: RequestMap =
        serde_json::from_str(r#"{"api_key":"sk-test","query":"sample","vector_store_id":"vs"}"#)
            .unwrap();
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let error = dispatch("avector_store_search", args).unwrap_err();
    assert!(error.to_string().contains("400"));
    server.finish().unwrap();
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
