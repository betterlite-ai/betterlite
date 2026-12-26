#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::BatchAnswers;
use rstest::rstest;

use super::request::{Call, Request, Routed};
use super::{Error, batch_json};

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
