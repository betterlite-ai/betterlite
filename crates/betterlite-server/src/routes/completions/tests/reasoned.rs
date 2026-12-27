use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_provider::operation::ChatCompletion;

use crate::routes::completions::bridge::converted;

const REPLY: &str = r#"{"id":"c","object":"chat.completion","created":7,"model":"grok-4","choices":[{"index":0,"message":{"role":"assistant","content":"the answer"},"finish_reason":"stop"}]}"#;

// a reasoning model's reply reaches the text answer as its content; LiteLLM's text conversion copies only message.content
#[test]
fn text_completion_reads_a_reasoned_reply() {
    let reply: ChatResponse = serde_json::from_str(REPLY).unwrap();
    let reasoned = reply.with_reasoning(vec![Some("the thinking".to_owned())]);
    let completion = ChatCompletion::OpenAi(Box::new(reasoned));
    let answer = converted(completion, HeaderMap::new(), Duration::ZERO).unwrap();
    let text = serde_json::to_value(&answer.response).unwrap();
    assert_eq!(text["choices"][0]["text"], "the answer");
    assert!(!text.to_string().contains("the thinking"), "{text}");
}
