#![cfg(test)]

use axum::http::StatusCode;

use super::support::Vendor;
use crate::generic_guardrail_contracts::GuardrailInputType::Response;
use std::collections::BTreeMap;

#[tokio::test]
async fn overlaps_and_keeps_order() {
    let mock = Vendor {
        reply: String::new(),
        choices: BTreeMap::from([
            (
                "a",
                r#"{"result":{"response":{"action":"modify","modified_text":"A"}}}"#,
            ),
            (
                "b",
                r#"{"result":{"response":{"action":"modify","modified_text":"B"}}}"#,
            ),
            ("c", r#"{"result":{"response":null}}"#),
        ]),
        poll: "",
        status: StatusCode::OK,
    }
    .start()
    .await;
    let output = mock
        .scan(Response, r#"{"texts":["c","b","a"]}"#)
        .await
        .unwrap();
    assert_eq!(output.texts.unwrap(), ["c", "B", "A"]);
    assert_eq!(mock.calls.lock().unwrap().len(), 3);
}
