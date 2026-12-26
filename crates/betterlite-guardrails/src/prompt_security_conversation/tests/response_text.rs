#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Response;
use crate::guardrail_base::contract::GuardrailContract as _;
use serde_json::from_str;

#[tokio::test]
async fn response_wire_shape() {
    let mut mock = fixture("{}").await;
    mock.guard.user = Some("default".to_owned());
    mock.guard.system_prompt = Some("system".to_owned());
    let mut data = from_str(r#"{"metadata":{"user_api_key_alias":"account"}}"#).unwrap();
    let input =
        from_str(r#"{"texts":["answer"],"images":["data:image/png;base64,QQ=="]}"#).unwrap();
    mock.guard
        .apply_guardrail(input, &mut data, Response, None)
        .await
        .unwrap();
    mock.scan(Response, r#"{"texts":["second"]}"#)
        .await
        .unwrap();
    let calls = mock.calls.lock().unwrap();
    assert_eq!(
        calls[0].payload,
        from_str(r#"{"response":"answer","user":"account","system_prompt":"system"}"#).unwrap()
    );
    assert_eq!(calls[0].headers["X-LiteLLM-Key-Alias"], "account");
    assert_eq!(calls[0].headers["APP-ID"], "sample-key");
    assert_eq!(calls[0].headers["Content-Type"], "application/json");
    assert_eq!(
        calls[1].payload,
        from_str(r#"{"response":"second","user":"default","system_prompt":"system"}"#).unwrap()
    );
    assert!(!calls[1].headers.contains_key("x-litellm-key-alias"));
    drop(calls);
    assert!(mock.files.lock().unwrap().is_empty());
}
