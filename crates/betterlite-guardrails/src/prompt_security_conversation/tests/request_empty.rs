#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use rstest::rstest;

#[rstest]
#[case::absent("{}")]
#[case::empty(r#"{"texts":[],"structured_messages":[]}"#)]
#[case::excluded(
    r#"{"texts":["no fallback"],"structured_messages":[{"role":"tool","content":"private"}]}"#
)]
#[tokio::test]
async fn skips_protect(#[case] input: &str) {
    let mock = fixture("bad").await;
    assert_eq!(
        mock.scan(Request, input).await.unwrap(),
        serde_json::from_str(input).unwrap()
    );
    assert!(mock.calls.lock().unwrap().is_empty());
}
