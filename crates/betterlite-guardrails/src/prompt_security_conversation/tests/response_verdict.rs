#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Response;
use rstest::rstest;

#[rstest]
#[case::no_result("{}")]
#[case::no_response(r#"{"result":{"prompt":{"action":"block"}}}"#)]
#[case::null_response(r#"{"result":{"response":null}}"#)]
#[case::missing_action(r#"{"result":{"response":{"modified_text":"bad"}}}"#)]
#[case::unknown(r#"{"result":{"response":{"action":"Modify","modified_text":"bad"}}}"#)]
#[case::missing_text(r#"{"result":{"response":{"action":"modify"}}}"#)]
#[tokio::test]
async fn retains_original(#[case] reply: &str) {
    let mock = fixture(reply).await;
    let output = mock.scan(Response, r#"{"texts":["ok"]}"#).await.unwrap();
    assert_eq!(output.texts.unwrap(), ["ok"]);
    assert_eq!(output.stream_holdback_chars, Some(vec![2]));
}

#[rstest]
#[case::absent("{}")]
#[case::empty(r#"{"texts":[],"stream_holdback_chars":[7]}"#)]
#[tokio::test]
async fn no_choices(#[case] input: &str) {
    let mock = fixture("invalid").await;
    assert_eq!(
        mock.scan(Response, input).await.unwrap(),
        serde_json::from_str(input).unwrap()
    );
    assert!(mock.calls.lock().unwrap().is_empty());
}
