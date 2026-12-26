#![cfg(test)]

use std::mem;

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use crate::guardrail_base::contract::GuardrailContract as _;
use serde_json::from_str;

#[tokio::test]
async fn sends_user_messages_and_alias() {
    let mut mock = fixture("{}").await;
    mock.guard.user = Some("default".to_owned());
    mock.guard.system_prompt = Some("instructions".to_owned());
    let mut data = from_str(r#"{"litellm_metadata":{"user_api_key_alias":"key"},"metadata":{"user_api_key_alias":"ignored"}}"#).unwrap();
    let input =
        from_str(r#"{"texts":["one","two"],"structured_messages":[],"model":"abc"}"#).unwrap();
    mock.guard
        .apply_guardrail(input, &mut data, Request, None)
        .await
        .unwrap();
    let calls = mem::take(&mut *mock.calls.lock().unwrap());
    assert_eq!(calls.len(), 1);
    let request = &calls[0];
    assert_eq!(request.headers["APP-ID"], "sample-key");
    assert_eq!(request.headers["content-type"], "application/json");
    assert_eq!(request.headers["X-LiteLLM-Key-Alias"], "key");
    assert_eq!(request.payload,from_str(r#"{"user":"key","system_prompt":"instructions","messages":[{"role":"user","content":"one"},{"role":"user","content":"two"}]}"#).unwrap());
}

#[tokio::test]
async fn prefers_structured_input() {
    let mut mock = fixture("{}").await;
    mock.guard.user = Some("account".to_owned());
    mock.scan(Request,r#"{"texts":["ignored"],"structured_messages":[{"role":"assistant","content":"answer","name":"bot"},{"role":"function","content":"excluded"}]}"#).await.unwrap();
    let calls = mem::take(&mut *mock.calls.lock().unwrap());
    assert!(!calls[0].headers.contains_key("x-litellm-key-alias"));
    assert_eq!(calls[0].payload,from_str(r#"{"user":"account","system_prompt":null,"messages":[{"role":"assistant","content":"answer","name":"bot"}]}"#).unwrap());
}
