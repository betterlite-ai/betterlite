#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use crate::guardrail_base::inputs::GuardrailApiInputs;
use rstest::rstest;
use serde_json::from_str;

#[rstest]
#[case::short(r#"[{"content":"A"}]"#, r#"["A"]"#)]
#[case::long(
    r#"[{"content":"A"},{"content":"B"},{"content":"C"}]"#,
    r#"["A","B","C"]"#
)]
#[case::failed_slot(r#"[{"content":"A"},{}]"#, r#"["A"]"#)]
#[case::no_text(r#"[{},{}]"#, r#"["keep"]"#)]
#[tokio::test]
async fn no_partial_replacement(#[case] modified: &str, #[case] expected: &str) {
    let reply = format!(
        r#"{{"result":{{"prompt":{{"action":"modify","modified_messages":{modified}}}}}}}"#
    );
    let mock = fixture(&reply).await;
    let input = r#"{"texts":["keep"],"structured_messages":[{"role":"user","content":"a"},{"role":"assistant","content":"b"}]}"#;
    let output = mock.scan(Request, input).await.unwrap();
    let mut wanted: GuardrailApiInputs = from_str(input).unwrap();
    wanted.texts = Some(from_str(expected).unwrap());
    assert_eq!(output, wanted);
}
