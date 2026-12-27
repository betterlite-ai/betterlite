#![cfg(test)]

use crate::completion::ports::SystemClock;
use crate::responses::tool_calls::NativeToolCalls;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, GenericStream as _};
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_sdk::router_call_types::ports::Assistants as _;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::BatchAnswers;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;
use rstest::rstest;
use serde_json::Number;

use super::chat_messages;
use super::request::{Call, Request, Routed};
use super::wiring::{AssistantCalls, direct};
use super::{Error, PassthroughBody, Relay, batch_json, provider, register};
use crate::completion::setup::outbound_client;
use crate::router_call::convert::{ConvertError, generic_request};
use betterlite_core::api::responses_stream_driver::source::PrefetchedSource;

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
#[case::create_base(
    "acreate_batch",
    r#"{"model":"m","api_base":"http://127.0.0.1"}"#,
    "api_base"
)]
#[case::retrieve_base(
    "aretrieve_batch",
    r#"{"model":"m","base_url":"http://127.0.0.1"}"#,
    "base_url"
)]
#[case::cancel_base("acancel_batch", r#"{"model":"m","api_base":null}"#, "api_base")]
#[case::list_base("alist_batches", r#"{"model":"m","base_url":null}"#, "base_url")]
#[case::upload_base(
    "acreate_file",
    r#"{"model":"m","api_base":"https://unused.invalid"}"#,
    "api_base"
)]
#[case::upload_fallback(
    "acreate_file",
    r#"{"model":"base_url","fallbacks":[{"base_url":[{"model":"m","api_base":"https://unused.invalid"}]}]}"#,
    "api_base"
)]
#[case::upload_nested(
    "acreate_file",
    r#"{"model":"m","fallbacks":[{"model":"m","fallbacks":[{"model":"m","base_url":"https://unused.invalid"}]}]}"#,
    "base_url"
)]
#[case::upload_parameter_list(
    "acreate_file",
    r#"{"model":"m","content_policy_fallbacks":[{"tags":["a"],"model":"m","api_base":"https://unused.invalid"}]}"#,
    "api_base"
)]
#[case::upload_context(
    "acreate_file",
    r#"{"model":"m","context_window_fallbacks":[{"m":[{"model":"m","base_url":"https://unused.invalid"}]}]}"#,
    "base_url"
)]
#[case::fallback_base(
    "acreate_batch",
    r#"{"model":"m","fallbacks":[{"model":"m","api_base":"https://unused.invalid"}]}"#,
    "api_base"
)]
#[case::group_fallback_base(
    "acreate_batch",
    r#"{"model":"m","fallbacks":[{"m":[{"model":"m","base_url":"https://unused.invalid"}]}]}"#,
    "base_url"
)]
fn endpoint_bad_fields(#[case] name: &str, #[case] text: &str, #[case] field: &str) {
    let error = Request::parse(name, text).unwrap_err();
    assert!(error.to_string().contains(field), "{error}");
}

#[rstest]
#[case::create("acreate_batch", "api_base")]
#[case::retrieve("aretrieve_batch", "base_url")]
#[case::cancel("acancel_batch", "api_base")]
#[case::list("alist_batches", "base_url")]
#[case::file("acreate_file", "api_base")]
#[case::moderation("moderation", "api_base")]
#[case::moderation_alias("moderation", "base_url")]
fn endpoint_generic_batch_base(#[case] name: &str, #[case] field: &str) {
    let text = format!(r#"{{"call_type":"{name}","args":{{"{field}":null}}}}"#);
    let Err(error) = generic_request(&text) else {
        panic!("expected a destination error");
    };
    assert!(matches!(error, ConvertError::Field { field: rejected, .. } if rejected == field));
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
    let tools = NativeToolCalls::new().unwrap();
    let ports = provider::entries(&client, clock, BTreeMap::new(), tools.cache).unwrap();
    GenericExecutors::new(ports.entries).unwrap()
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
    r#"{"model":"openai/text-embedding-3-small","input":["hi"],"dimensions":1}"#,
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
#[case::headers(
    "aembedding",
    r#"{"model":"openai/text-embedding-3-small","input":["hi"],"extra_headers":{"x-sample":"beta"},"extra_body":{"note":"test"}}"#,
    EMBEDDING,
    "POST /v1/embeddings",
    "note"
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
    r#"{"model":"openai/omni-moderation-latest","input":"hello","user":"viewer","extra_headers":{"x-sample":"beta"},"extra_body":{"note":"ignored"}}"#,
    MODERATION,
    "POST /v1/moderations",
    "input"
)]
#[case::extra(
    "aembedding",
    r#"{"model":"openai/text-embedding-3-small","input":["hi"],"extra_body":{"note":"kept","dimensions":2},"dimensions":1,"input_type":"query","organization":"org-test","timeout":8,"optional":null}"#,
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
        reply(
            "200 OK",
            &[("content-type", "application/json"), ("x-trace", "route")],
            response,
        ),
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
    check_hidden(&answer, &base, name);
    let request = server.finish().unwrap();
    assert!(request.line.starts_with(path), "{}", request.line);
    assert!(request.head.contains("Bearer sk-test"));
    assert!(request.body.contains(key));
    assert!(!request.body.contains("sk-test"));
    assert!(!request.body.contains("private"));
    assert!(!request.body.contains("extra_body"));
    if name == "moderation" {
        assert!(!request.head.contains("x-sample"));
        assert_eq!(
            arguments(&request.body),
            arguments(r#"{"model":"omni-moderation-latest","input":"hello"}"#)
        );
    }
    if name != "moderation" && args.contains("extra_headers") {
        assert!(request.head.contains("x-sample: beta"));
        assert_eq!(
            arguments(&request.body).get("note"),
            Some(&Json::Text("test".to_owned()))
        );
    }
    if args.contains("input_type") {
        assert!(!request.head.contains("openai-organization"));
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
    // The OpenAI client merges extra_body over the named request fields.
    assert_eq!(
        data.get("dimensions"),
        Some(&serde_json::from_str::<Json>("2").unwrap())
    );
}

#[rstest]
#[case::unknown("moderation", "unhandled")]
fn endpoint_unsupported_parameter(#[case] name: &str, #[case] key: &str) {
    let mut args: RequestMap =
        serde_json::from_str(r#"{"model":"openai/small","input":"hi"}"#).unwrap();
    args.insert(key.to_owned(), Json::Object(RequestMap::new()));
    let error = failure(name, args);
    assert!(error.to_string().contains(key), "{error}");
}

fn check_hidden(answer: &RequestMap, base: &Json, name: &str) {
    let Some(Json::Object(hidden)) = answer.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    assert_eq!(hidden.get("api_base"), Some(base));
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("expected response headers")
    };
    if name == "moderation" {
        assert!(headers.is_empty());
    } else {
        assert_eq!(
            headers.get("llm_provider-x-trace"),
            Some(&Json::Text("route".to_owned()))
        );
    }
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
#[case::acreate_file("acreate_file")]
#[case::acreate_batch("acreate_batch")]
#[case::avector_store_create("avector_store_create")]
#[case::acancel_batch("acancel_batch")]
#[case::alist_batches("alist_batches")]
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

#[rstest]
#[case::generation(
    "avideo_generation",
    r#"{"model":"openai/sora-2","prompt":"cat"}"#,
    r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    "POST /v1/videos "
)]
#[case::list(
    "video_list",
    r#"{"model":"openai/sora-2","limit":2}"#,
    r#"{"object":"list","data":[]}"#,
    "GET /v1/videos?limit=2 "
)]
#[case::status(
    "avideo_status",
    r#"{"model":"openai/sora-2","video_id":"vid-1"}"#,
    r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    "GET /v1/videos/vid-1 "
)]
#[case::remix(
    "video_remix",
    r#"{"model":"openai/sora-2","video_id":"vid-1","prompt":"cat"}"#,
    r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    "POST /v1/videos/vid-1/remix "
)]
#[case::edit(
    "avideo_edit",
    r#"{"model":"openai/sora-2","video_id":"vid-1","prompt":"cat"}"#,
    r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    "POST /v1/videos/edits "
)]
#[case::extend(
    "video_extension",
    r#"{"model":"openai/sora-2","video_id":"vid-1","prompt":"cat","seconds":"4"}"#,
    r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    "POST /v1/videos/extensions "
)]
#[case::create_character(
    "avideo_create_character",
    r#"{"model":"openai/sora-2","name":"hero","video":"clip.mp4"}"#,
    r#"{"id":"char-1","object":"character","created_at":1,"name":"hero"}"#,
    "POST /v1/videos/characters "
)]
#[case::character(
    "video_get_character",
    r#"{"model":"openai/sora-2","character_id":"char-1"}"#,
    r#"{"id":"char-1","object":"character","created_at":1,"name":"hero"}"#,
    "GET /v1/videos/characters/char-1 "
)]
#[case::content(
    "avideo_content",
    r#"{"model":"openai/sora-2","video_id":"vid-1"}"#,
    "video-bytes",
    "GET /v1/videos/vid-1/content "
)]
fn endpoint_video(
    #[case] name: &str,
    #[case] arguments: &str,
    #[case] body: &str,
    #[case] path: &str,
) {
    let server = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut args: RequestMap = serde_json::from_str(arguments).unwrap();
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let answer = dispatch(name, args).unwrap();
    if name == "avideo_content" {
        assert!(matches!(answer, GenericOutcome::Bytes(data) if data == body.as_bytes()));
    } else {
        assert!(matches!(answer, GenericOutcome::Json(Json::Object(_))));
    }
    let request = server.finish().unwrap();
    assert!(request.line.starts_with(path), "{}", request.line);
    assert!(!request.body.contains("sk-test"));
    assert!(request.head.contains("Bearer sk-test"));
    if name == "avideo_generation" {
        assert!(request.head.contains("multipart/form-data"));
        assert!(request.body.contains("cat"));
    }
}

#[test]
fn endpoint_events() {
    let source = PrefetchedSource::new(vec![
        Ok(Vec::new()),
        Ok(b"true".to_vec()),
        Ok(b"[DONE]".to_vec()),
        Ok(b"false".to_vec()),
    ]);
    let mut relay = Relay::Events(Box::new(source));
    let runtime = get_runtime();
    assert_eq!(
        runtime.block_on(relay.next_chunk()).unwrap(),
        Some(b"true".to_vec())
    );
    assert_eq!(runtime.block_on(relay.next_chunk()).unwrap(), None);
    runtime.block_on(relay.close());
    assert_eq!(runtime.block_on(relay.next_chunk()).unwrap(), None);
}

fn resource(
    name: &str,
    args: &str,
    body: &str,
    status: &str,
) -> (Result<GenericOutcome, GenericError>, String, String) {
    let server = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut fields: RequestMap = serde_json::from_str(args).unwrap();
    fields.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    fields.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let result = dispatch(name, fields);
    let request = server.finish().unwrap();
    (result, request.line, request.body)
}

#[test]
fn endpoint_edit() {
    let args = r#"{"model":"openai/gpt-image-1","image":["YQ==",{"filename":"lake.png","data_base64":"Yg==","content_type":"image/webp"}],"prompt":"cat"}"#;
    let (result, line, body) = resource("aimage_edit", args, IMAGE, "200 OK");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an image edit")
    };
    let hidden = arguments(&serde_json::to_string(fields.get("_hidden_params").unwrap()).unwrap());
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("expected response headers")
    };
    assert_eq!(
        headers.get("llm_provider-content-type"),
        Some(&Json::Text("application/json".to_owned()))
    );
    assert!(line.starts_with("POST /v1/images/edits"));
    assert_eq!(body.matches(r#"name="image[]""#).count(), 2);
    assert!(body.contains("lake.png"));
    assert!(body.contains("image/webp"));
    assert!(body.contains("image.png"));
}

#[rstest]
#[case::vector(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees"}"#
)]
#[case::image(
    "aimage_edit",
    r#"{"model":"openai/dall-e-2","image":"YQ==","prompt":"cat"}"#
)]
fn endpoint_provider_timeout(#[case] name: &str, #[case] body: &str) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], "{}"),
        Duration::from_secs(2),
    )
    .unwrap();
    let mut args = arguments(body);
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    args.insert("timeout".to_owned(), serde_json::from_str("1").unwrap());
    let error = failure(name, args);
    server.finish().unwrap();
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "Timeout");
    assert_eq!(payload.status_code, Some(408));
}

#[test]
fn endpoint_upload() {
    let args = arguments(
        r#"{"file":{"filename":"data.txt","data_base64":"YWJj"},"purpose":"assistants","extra_headers":{"x-trace":"upload"}}"#,
    );
    let response = r#"{"id":"file-1","bytes":3,"created_at":1,"filename":"data.txt","object":"file","purpose":"assistants","status":"processed"}"#;
    let (result, line, head, body) = call_server("acreate_file", args, response);
    assert!(line.starts_with("POST /v1/files"));
    assert!(head.contains("x-trace: upload"));
    assert!(body.contains("assistants"));
    assert!(body.contains("data.txt"));
    assert!(body.contains("abc"));
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[rstest]
#[case::search(
    "avector_store_search",
    r#"{"vector_store_id":"vs-1","query":"trees"}"#,
    "/vs-1/search",
    "trees"
)]
#[case::create("avector_store_create", r#"{"name":"docs"}"#, "", "docs")]
#[case::create_sync("vector_store_create", r#"{"name":"docs"}"#, "", "docs")]
fn endpoint_store(
    #[case] name: &str,
    #[case] args: &str,
    #[case] path: &str,
    #[case] expected: &str,
) {
    let (result, line, body) = resource(name, args, r#"{"data":[]}"#, "200 OK");
    assert!(line.starts_with(&format!("POST /v1/vector_stores{path} ")));
    assert!(body.contains(expected));
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected store")
    };
    assert_eq!(
        fields,
        RequestMap::from([("data".to_owned(), Json::List(Vec::new()))])
    );
}

#[rstest]
#[case::disabled(false)]
#[case::enabled(true)]
fn endpoint_native_text(#[case] allow_override: bool) {
    let args = format!(
        r#"{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","max_tokens":3,"litellm_trace_id":"trace","allow_client_keepalive_override":{allow_override},"use_in_pass_through":false,"use_litellm_proxy":false,"use_xai_oauth":false,"merge_reasoning_content_in_choices":false}}"#
    );
    let answer = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"gpt-3.5-turbo-instruct","choices":[{"index":0,"text":"hi","logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
    let (result, line, body) = resource("text_completion", &args, answer, "200 OK");
    assert!(line.starts_with("POST /v1/completions"));
    let sent = arguments(&body);
    assert_eq!(sent.get("prompt"), Some(&Json::Text("cat".to_owned())));
    let tokens = Number::from(3_u8);
    assert_eq!(sent.get("max_tokens"), Some(&Json::Number(tokens)));
    assert!(!sent.contains_key("allow_client_keepalive_override"));
    assert!(!sent.contains_key("litellm_trace_id"));
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[rstest]
#[case::create("acreate_batch",r#"{"completion_window":"24h","endpoint":"/v1/chat/completions","input_file_id":"file-1","model":"openai/gpt-4o"}"#,"POST /v1/batches ")]
#[case::retrieve(
    "aretrieve_batch",
    r#"{"batch_id":"batch-1"}"#,
    "GET /v1/batches/batch-1 "
)]
#[case::list("alist_batches", r#"{"limit":3}"#, "GET /v1/batches?limit=3 ")]
#[case::cancel(
    "acancel_batch",
    r#"{"batch_id":"batch-1"}"#,
    "POST /v1/batches/batch-1/cancel "
)]
#[case::responses(
    "aresponses",
    r#"{"model":"openai/gpt-4o","input":"hello"}"#,
    "POST /v1/responses "
)]
#[case::image(
    "image_generation",
    r#"{"model":"openai/dall-e-3","prompt":"cat"}"#,
    "POST /v1/images/generations "
)]
fn endpoint_remote_failure(#[case] name: &str, #[case] args: &str, #[case] path: &str) {
    let (result, line, _body) = resource(
        name,
        args,
        r#"{"error":{"message":"no credentials","type":"authentication_error","code":"invalid_api_key"}}"#,
        "401 Unauthorized",
    );
    assert!(line.starts_with(path), "{line}");
    let Err(error) = result else {
        panic!("expected provider failure")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(401), "{error}");
}

#[test]
fn endpoint_direct() {
    let env = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "key".to_owned())]);
    let client = outbound_client(&env).unwrap();
    let tools = NativeToolCalls::new().unwrap();
    let entries =
        provider::entries(&client, Arc::new(SystemClock::new()), env, tools.cache).unwrap();
    let adapter = direct(&entries.state);
    assert!(Arc::ptr_eq(&adapter.catalog, &entries.state.catalog));
    assert!(Arc::ptr_eq(
        &adapter.executor.model_cost,
        &entries.state.executor.model_cost
    ));
}

#[rstest]
#[case::blocking("text_completion")]
#[case::asynchronous("atext_completion")]
fn endpoint_text_streams(#[case] name: &str) {
    let body = concat!(
        "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"model\":\"gpt-3.5-turbo-instruct\",\"created\":1,",
        "\"choices\":[{\"text\":\"trees\",\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    let server = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut args = arguments(
        r#"{"model":"openai/gpt-3.5-turbo-instruct","api_key":"sk-test","prompt":"cat","stream":true}"#,
    );
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let GenericOutcome::Json(Json::Object(fields)) = dispatch(name, args).unwrap() else {
        panic!("expected a buffered text stream")
    };
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .starts_with("POST /v1/completions ")
    );
    assert_eq!(fields.get("kind"), Some(&Json::Text("chunks".to_owned())));
    let Some(Json::List(chunks)) = fields.get("chunks") else {
        panic!("expected text chunks")
    };
    let Some(Json::Text(chunk)) = chunks.first() else {
        panic!("missing the first text chunk")
    };
    assert!(chunk.contains("trees"), "{chunk}");
}

#[test]
fn endpoint_text_chat() {
    let args = serde_json::from_str(r#"{"model":"openai/gpt-4o","prompt":"cat"}"#).unwrap();
    let GenericOutcome::Json(body) = dispatch("atext_completion", args).unwrap() else {
        panic!("expected chat request")
    };
    let messages: Json = serde_json::from_str(r#"[{"role":"user","content":"cat"}]"#).unwrap();
    assert_eq!(chat_messages(&body), Some(messages));
    assert_eq!(chat_messages(&Json::Bool(true)), None);
}

#[test]
fn endpoint_image_error() {
    let args = r#"{"model":"openai/dall-e-3","prompt":"cat"}"#;
    let (result, _line, _request) = resource(
        "image_generation",
        args,
        r#"{"error":{"message":"slow down","type":"rate_limit_error","code":"denied","param":"input"}}"#,
        "429 Too Many Requests",
    );
    let Err(error) = result else {
        panic!("expected rate limit")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(429));
    let Some(Json::Object(fields)) = payload.body else {
        panic!("missing body")
    };
    assert_eq!(fields.get("code"), Some(&Json::Text("429".to_owned())));
}

#[test]
fn endpoint_moderation_failure() {
    let response =
        r#"{"error":{"message":"rejected","type":"bad_input","param":"input","code":"denied"}}"#;
    let (result, line, _body) = resource(
        "moderation",
        r#"{"model":"openai/omni-moderation-latest","input":"hi"}"#,
        response,
        "400 Bad Request",
    );
    let Err(error) = result else {
        panic!("expected a moderation error")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert!(line.starts_with("POST /v1/moderations "));
    assert_eq!(payload.status_code, Some(400));
    let Some(Json::Object(fields)) = payload.body else {
        panic!("expected the moderation error body")
    };
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text("bad_input".to_owned()))
    );
    assert_eq!(fields.get("param"), Some(&Json::Text("input".to_owned())));
    assert_eq!(fields.get("code"), Some(&Json::Text("denied".to_owned())));
}

#[test]
fn endpoint_container_metadata() {
    let body =
        r#"{"id":"cntr_1","object":"container","created_at":1,"status":"active","name":"cat"}"#;
    let fields = arguments(r#"{"model":"openai/gpt-4o","name":"cat","model_info":{"id":"east"}}"#);
    let (result, line, _head, _body) = call_server("acreate_container", fields, body);
    let GenericOutcome::Json(Json::Object(container)) = result.unwrap() else {
        panic!("expected container response fields")
    };
    let Some(Json::Object(hidden)) = container.get("_hidden_params") else {
        panic!("expected container deployment metadata")
    };
    assert!(line.starts_with("POST /v1/containers "));
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    assert!(matches!(hidden.get("api_base"), Some(Json::Text(base)) if base.ends_with("/v1")));
}

#[test]
fn endpoint_listing_error() {
    let body = r#"{"error":{"message":"bad batch","type":"invalid_request_error","code":"denied","param":"batch_id"}}"#;
    let (result, line, _request) = resource(
        "acancel_batch",
        r#"{"batch_id":"batch-1"}"#,
        body,
        "400 Bad Request",
    );
    assert!(line.starts_with("POST /v1/batches/batch-1/cancel"));
    let Err(error) = result else {
        panic!("expected failed cancellation")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    let Some(Json::Object(fields)) = payload.body else {
        panic!("missing provider fields")
    };
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text("invalid_request_error".to_owned()))
    );
    assert_eq!(fields.get("code"), Some(&Json::Text("denied".to_owned())));
    assert_eq!(
        fields.get("param"),
        Some(&Json::Text("batch_id".to_owned()))
    );
}

#[test]
fn endpoint_mock_embedding() {
    let args=serde_json::from_str(r#"{"model":"openai/text-embedding-3-small","input":"hi","headers":{"x-test":"a"},"mock_response":"error"}"#).unwrap();
    let error = failure("aembedding", args);
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "APIConnectionError");
    assert!(payload.message.contains("Mock error"));
}

#[test]
fn endpoint_text_alias() {
    let args = r#"{"model":"public","prompt":"cat"}"#;
    let (result, line, body) = resource(
        "text_completion",
        args,
        r#"{"error":{"message":"wrong prompt"}}"#,
        "400 Bad Request",
    );
    assert!(line.starts_with("POST /v1/completions"));
    assert!(body.contains("cat"));
    let Err(error) = result else {
        panic!("expected a bad request")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(400));
}

#[test]
fn endpoint_malformed_reply() {
    let (result, _line, _request) = resource(
        "image_generation",
        r#"{"model":"openai/dall-e-3","prompt":"cat"}"#,
        "{",
        "200 OK",
    );
    let Err(error) = result else {
        panic!("expected an image decoding error")
    };
    assert!(!error.to_string().is_empty());
    let (store, _path, _query) = resource(
        "avector_store_search",
        r#"{"vector_store_id":"vs-1","query":"trees"}"#,
        "{}",
        "400 Bad Request",
    );
    let Err(rejected) = store else {
        panic!("expected rejected search")
    };
    assert_eq!(
        super::NativeErrorPayload::from_generic_error(&rejected).status_code,
        Some(400)
    );
}

#[test]
fn endpoint_video_decode_error() {
    let (result, line, _body) =
        resource("video_list", r#"{"model":"openai/sora-2"}"#, "{", "200 OK");
    assert!(line.starts_with("GET /v1/videos "));
    let Err(error) = result else {
        panic!("expected invalid video list JSON")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "InternalServerError");
    assert_eq!(payload.status_code, Some(500));
}
include!("tests/provider_cases.rs");
include!("tests/batch_sdk.rs");
include!("tests/failures.rs");
include!("tests/fields_headers.rs");
include!("tests/embedding_resources.rs");
include!("tests/video_wiring.rs");
