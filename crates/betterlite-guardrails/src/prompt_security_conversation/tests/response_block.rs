#![cfg(test)]

use axum::http::StatusCode;

use super::support::{Vendor, fixture};
use crate::generic_guardrail_contracts::GuardrailInputType::Response;
use crate::guardrail_base::failure::GuardrailFailure;
use std::collections::BTreeMap;

#[tokio::test]
async fn blocking_choices_only() {
    let mock = Vendor {
        reply: String::new(),
        choices: BTreeMap::from([
            (
                "a",
                r#"{"result":{"response":{"action":"block","violations":["last"]}}}"#,
            ),
            (
                "b",
                r#"{"result":{"response":{"action":"allow","violations":["ignored"]}}}"#,
            ),
            (
                "c",
                r#"{"result":{"response":{"action":"block","violations":["one","two"]}}}"#,
            ),
        ]),
        poll: "",
        status: StatusCode::OK,
    }
    .start()
    .await;
    let error = mock
        .scan(Response, r#"{"texts":["c","b","a"]}"#)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        GuardrailFailure::Http {
            status: 400,
            detail: "Blocked by Prompt Security, Violations: one, two, last".to_owned()
        }
    );
}

#[tokio::test]
async fn blocks_even_without_reasons() {
    let mock = fixture(r#"{"result":{"response":{"action":"block"}}}"#).await;
    let error = mock.scan(Response, r#"{"texts":["x"]}"#).await.unwrap_err();
    assert_eq!(
        error,
        GuardrailFailure::Http {
            status: 400,
            detail: "Blocked by Prompt Security, Violations: ".to_owned()
        }
    );
}
