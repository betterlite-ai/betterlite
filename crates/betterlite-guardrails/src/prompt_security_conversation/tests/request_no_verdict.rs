#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use rstest::rstest;

#[rstest]
#[case::no_result("{}")]
#[case::no_prompt(r#"{"result":{}}"#)]
#[case::null_prompt(r#"{"result":{"prompt":null}}"#)]
#[case::absent_action(r#"{"result":{"prompt":{"modified_messages":[{"content":"wrong"}]}}}"#)]
#[case::null_action(r#"{"result":{"prompt":{"action":null}}}"#)]
#[case::allow(
    r#"{"result":{"prompt":{"action":"allow","modified_messages":[{"content":"wrong"}]}}}"#
)]
#[case::unknown(r#"{"result":{"prompt":{"action":"MODIFY"}}}"#)]
#[case::empty_modify(r#"{"result":{"prompt":{"action":"modify"}}}"#)]
#[tokio::test]
async fn preserves_inputs(#[case] reply: &str) {
    let mock = fixture(reply).await;
    let input = r#"{"texts":["keep"],"model":"abc"}"#;
    assert_eq!(
        mock.scan(Request, input).await.unwrap(),
        serde_json::from_str(input).unwrap()
    );
    assert_eq!(mock.calls.lock().unwrap().len(), 1);
}
