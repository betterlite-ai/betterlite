use std::sync::{Arc, Mutex};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::answer_hidden;
use super::support::{Harness, chat_stream, deployment, json, lock, settings, text};
use crate::call_setup::correlation::CallOutcome;
use crate::router_completion::ports::ApiBaseLookup;

#[derive(Default)]
struct Lookup(Mutex<Vec<(String, JsonObject)>>);

impl ApiBaseLookup for Lookup {
    fn api_base(&self, model: &str, litellm_params: &JsonObject) -> Option<String> {
        lock(&self.0).push((model.to_owned(), litellm_params.clone()));
        Some(String::from("https://resolved.test"))
    }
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
    Arc::get_mut(&mut harness.router.parts).unwrap().api_base = recorder;
    let streaming = matches!(outcome, CallOutcome::ChatStream(_));
    let hidden = answer_hidden(&harness, outcome, blocking).await;
    assert_eq!(hidden.contains_key("kept"), !streaming);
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
