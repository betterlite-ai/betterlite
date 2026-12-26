use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;

use crate::azure_dispatch::call::Composition;
use crate::operation::{ChatOperation, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

// a user turn, a system turn, the reply, a developer turn and a last user turn, in the order the caller sent them
const MIXED: &str = r#"{"model":"g","messages":[{"role":"user","content":"u1"},{"role":"system","content":"s1"},{"role":"assistant","content":"a1"},{"role":"developer","content":"d1"},{"role":"user","content":"u2"}]}"#;
const SENT_ORDER: [&str; 5] = ["u1", "s1", "a1", "d1", "u2"];
const INSTRUCTIONS_FIRST: [&str; 5] = ["s1", "d1", "u1", "a1", "u2"];

// the part of a chat body these tests read: each message text in the order the provider receives it
#[derive(Deserialize)]
struct SentBody {
    messages: Vec<SentMessage>,
}

#[derive(Deserialize)]
struct SentMessage {
    content: String,
}

// the deployment every slug here posts through, with litellm.openai_system_messages_first as the call read it
fn deployment(system_messages_first: bool) -> Deployment {
    let mut params = IndexMap::new();
    params.insert(String::from("model"), JsonValue::Text(String::from("up")));
    params.insert(
        String::from("api_base"),
        JsonValue::Text(String::from("https://resource.openai.azure.com")),
    );
    params.insert(
        String::from("api_key"),
        JsonValue::Text(String::from("configured-key")),
    );
    let mut deployment = Deployment::from_params(params).expect("the deployment");
    deployment.openai_system_messages_first = system_messages_first;
    deployment
}

// the text of each message the provider would receive, in the order of its body
fn sent_contents(slug: &str, system_messages_first: bool) -> Vec<String> {
    let provider =
        Provider::from_slug(slug, &Arc::new(Composition::default())).expect("the slug resolves");
    let request = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up"),
        request: ChatRequest::parse(MIXED.as_bytes()).expect("the chat request"),
        control: ControlOptions::default(),
    }));
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let prepared = provider
        .prepare(&request, &deployment(system_messages_first), &catalog)
        .expect("the prepared chat");
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("a buffered chat prepares the chat request");
    };
    let body: SentBody = serde_json::from_slice(&chat.http.body).expect("the body");
    body.messages
        .into_iter()
        .map(|message| message.content)
        .collect()
}

// OPENAI_SYSTEM_MESSAGES_FIRST_PROVIDERS is openai and azure; every other provider keeps the caller's order
#[rstest]
#[case::openai_with_the_flag("openai", true, INSTRUCTIONS_FIRST)]
#[case::openai_without_the_flag("openai", false, SENT_ORDER)]
#[case::azure_with_the_flag("azure", true, INSTRUCTIONS_FIRST)]
#[case::azure_without_the_flag("azure", false, SENT_ORDER)]
#[case::aiohttp_openai_never_reorders("aiohttp_openai", true, SENT_ORDER)]
fn system_messages_first_orders_the_chat_body(
    #[case] slug: &str,
    #[case] system_messages_first: bool,
    #[case] expected: [&str; 5],
) {
    assert_eq!(sent_contents(slug, system_messages_first), expected);
}
