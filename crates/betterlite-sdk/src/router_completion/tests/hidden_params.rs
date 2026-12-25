use std::sync::{Arc, Mutex};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::support::{Harness, chat_request, chat_stream, deployment, json, lock, settings, text};
use crate::call_setup::correlation::CallOutcome;
use crate::router_completion::ports::ApiBaseLookup;
use crate::router_completion::types::{AsyncAnswer, SyncAnswer};

#[derive(Default)]
struct Lookup(Mutex<Vec<(String, JsonObject)>>);

impl ApiBaseLookup for Lookup {
    fn api_base(&self, model: &str, litellm_params: &JsonObject) -> Option<String> {
        lock(&self.0).push((model.to_owned(), litellm_params.clone()));
        Some(String::from("https://resolved.test"))
    }
}

fn identity(body: &Json) -> JsonObject {
    let Json::Object(fields) = body else {
        panic!("expected response object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("missing response metadata")
    };
    assert_eq!(hidden.get("kept"), Some(&Json::Bool(true)));
    hidden.clone()
}

#[rstest]
#[case::body(
    CallOutcome::Response(json(r#"{"_hidden_params":{"kept":true}}"#)),
    Some("dep-1")
)]
#[case::responses(
    CallOutcome::ResponsesStream(json(r#"{"_hidden_params":{"kept":true}}"#)),
    None
)]
#[case::stream(chat_stream(Vec::new()), Some("dep-1"))]
#[case::anonymous_stream(chat_stream(Vec::new()), None)]
#[tokio::test]
async fn deployment_identity(
    #[case] outcome: CallOutcome,
    #[case] identifier: Option<&str>,
    #[values(false, true)] blocking: bool,
) {
    let mut picked = deployment("group", "openai/gpt-4o");
    if identifier.is_none() {
        picked.model_info.clear();
    }
    let params = picked.litellm_params.clone();
    let mut harness = Harness::new(settings(), picked);
    let lookup = Arc::new(Lookup::default());
    let recorder = Arc::clone(&lookup);
    let router = &mut harness.router;
    Arc::get_mut(&mut router.parts).unwrap().api_base = recorder;
    let mut call = chat_request("group");
    let streaming = matches!(outcome, CallOutcome::ChatStream(_));
    call.insert(String::from("stream"), Json::Bool(streaming));
    let hidden = if blocking {
        lock(&harness.sync_target.queue).push_back(Ok(outcome));
        match router.completion(call, None, None).await.unwrap() {
            SyncAnswer::Response(body) => identity(&body),
            SyncAnswer::Stream(stream) => stream.hidden_params(),
        }
    } else {
        lock(&harness.async_target.queue).push_back(Ok(outcome));
        match router.acompletion(call, None, None).await.unwrap() {
            AsyncAnswer::Response(body) => identity(&body),
            AsyncAnswer::Stream(stream) => stream.hidden_params(),
        }
    };
    assert_eq!(
        hidden.get("model_id"),
        Some(&identifier.map_or(Json::Null, text))
    );
    assert_eq!(hidden.get("api_base"), Some(&text("https://resolved.test")));
    assert_eq!(hidden.contains_key("additional_headers"), streaming);
    assert_eq!(
        *lock(&lookup.0),
        vec![(String::from("openai/gpt-4o"), params)]
    );
}
