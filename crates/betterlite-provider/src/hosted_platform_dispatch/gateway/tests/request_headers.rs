#![cfg(test)]

use betterlite_prompts::arguments::json::Object;

use super::{HostedPlatform, catalog, chat, routed_deployment};
use crate::prepared::PreparedRequest;

#[test]
fn groq_chat_keeps_the_key_over_extra_headers() {
    let model = "llama-3.1-8b-instant";
    let (provider, entry) =
        routed_deployment(HostedPlatform::Groq, model, "https://groq.example/v1");
    let operation = chat(
        model,
        false,
        ",\"extra_headers\":{\"x-trace\":\"one\",\"Authorization\":\"Bearer caller\"}",
    );
    let prepared = provider
        .prepare(&operation, &entry, &catalog())
        .expect("the groq chat prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    assert_eq!(sent.chat.http.headers.get("x-trace").unwrap(), "one");
    assert_eq!(
        sent.chat.http.headers.get("authorization").unwrap(),
        "Bearer key",
        "the arm sets the deployment key over the caller's map"
    );
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert!(body.get("extra_headers").is_none());
    assert!(body.get("headers").is_none());
}
