#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;

#[tokio::test]
async fn flattens_slots_in_order() {
    let mock = fixture(r#"{"result":{"prompt":{"action":"modify","modified_messages":[{"content":[{"text":"first"},{"text":"second"}]},{},{"content":""},{"content":"last"}]}}}"#).await;
    let output = mock.scan(Request, r#"{"texts":["old"]}"#).await.unwrap();
    assert_eq!(output.texts.unwrap(), ["first", "second", "", "last"]);
}
