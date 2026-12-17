#![cfg(test)]

use axum::http::StatusCode;

use super::support::Vendor;
use crate::generic_guardrail_contracts::GuardrailInputType::Response;
use std::collections::BTreeMap;

#[tokio::test]
async fn holds_each_returned_text() {
    let mock = Vendor {
        reply: String::new(),
        choices: BTreeMap::from([
            (
                "one",
                r#"{"result":{"response":{"action":"modify","modified_text":"\u00e9\ud83c\udf1f"}}}"#,
            ),
            (
                "two",
                r#"{"result":{"response":{"action":"modify","modified_text":""}}}"#,
            ),
            (
                "three",
                r#"{"result":{"response":{"action":"modify","modified_text":null}}}"#,
            ),
            (
                "four",
                r#"{"result":{"response":{"action":"allow","modified_text":"ignored"}}}"#,
            ),
        ]),
        poll: "",
        status: StatusCode::OK,
    }
    .start()
    .await;
    let output = mock
        .scan(
            Response,
            r#"{"texts":["one","two","three","four"],"model":"keep","stream_holdback_chars":[1]}"#,
        )
        .await
        .unwrap();
    assert_eq!(
        output.texts.unwrap(),
        ["\u{e9}\u{1f31f}", "", "three", "four"]
    );
    assert_eq!(output.stream_holdback_chars, Some(vec![2, 0, 5, 4]));
    assert_eq!(output.model.as_deref(), Some("keep"));
}
