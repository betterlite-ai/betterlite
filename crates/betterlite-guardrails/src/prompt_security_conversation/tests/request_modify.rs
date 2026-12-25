#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use rstest::rstest;
use serde_json::from_str;

#[rstest]
#[case::filtered(false,r#"{"result":{"prompt":{"action":"modify","modified_messages":[{"content":"safe"}]}}}"#,r#"{"texts":["safe"],"structured_messages":[{"role":"tool","content":"result"},{"role":"user","name":"me","content":"safe"}],"model":"example"}"#)]
#[case::included(true,r#"{"result":{"prompt":{"action":"modify","modified_messages":[{"role":"other","content":"hidden"},{"content":"safe"}]}}}"#,r#"{"texts":["hidden","safe"],"structured_messages":[{"role":"tool","content":"hidden"},{"role":"user","name":"me","content":"safe"}],"model":"example"}"#)]
#[tokio::test]
async fn maps_back_to_original_roles(
    #[case] enabled: bool,
    #[case] reply: &str,
    #[case] expected: &str,
) {
    let mut mock = fixture(reply).await;
    mock.guard.check_tool_results = enabled;
    let input = r#"{"texts":["secret"],"structured_messages":[{"role":"tool","content":"result"},{"role":"user","name":"me","content":"secret"}],"model":"example"}"#;
    assert_eq!(
        mock.scan(Request, input).await.unwrap(),
        from_str(expected).unwrap()
    );
    if enabled {
        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls[0].payload,from_str(r#"{"messages":[{"role":"other","content":"result"},{"role":"user","name":"me","content":"secret"}],"user":null,"system_prompt":null}"#).unwrap());
    }
}

#[tokio::test]
async fn flat_only() {
    let mock = fixture(
        r#"{"result":{"prompt":{"action":"modify","modified_messages":[{"content":"new"}]}}}"#,
    )
    .await;
    let output = mock.scan(Request, r#"{"texts":["old"]}"#).await.unwrap();
    assert_eq!(output.texts.unwrap(), ["new"]);
    assert_eq!(output.structured_messages, None);
}
