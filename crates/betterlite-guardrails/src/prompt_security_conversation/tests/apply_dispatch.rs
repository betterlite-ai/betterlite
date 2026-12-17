#![cfg(test)]

use std::collections::BTreeMap;

use super::support::{Vendor, fixture};
use crate::generic_guardrail_contracts::GuardrailInputType::{Request, Response};
use crate::guardrail_base::failure::GuardrailFailure;
use axum::http::StatusCode;

#[tokio::test]
async fn picks_verdict_side() {
    let mock = fixture(r#"{"result":{"prompt":{"action":"block"},"response":{"action":"modify","modified_text":"safe"}}}"#).await;
    let input = r#"{"texts":["original"]}"#;
    assert_eq!(
        mock.scan(Request, input).await.unwrap_err(),
        GuardrailFailure::Http {
            status: 400,
            detail: "Blocked by Prompt Security, Violations: ".to_owned()
        }
    );
    assert_eq!(
        mock.scan(Response, input).await.unwrap().texts.unwrap(),
        ["safe"]
    );
    assert_eq!(mock.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rejects_failed_status() {
    let vendor = Vendor {
        reply: "{}".to_owned(),
        choices: BTreeMap::new(),
        poll: "",
        status: StatusCode::UNAUTHORIZED,
    };
    let mock = vendor.start().await;
    let failure = mock
        .scan(Request, r#"{"texts":["text"]}"#)
        .await
        .unwrap_err();
    assert!(matches!(failure, GuardrailFailure::Other(_)));
    assert!(failure.to_string().contains("401"));
}

#[tokio::test]
async fn bounds_and_decodes() {
    let mut mock = fixture("{}").await;
    let body = r#"{"texts":["test"]}"#;
    mock.guard.files.settings.max_response_bytes = 2;
    mock.scan(Request, body).await.unwrap();
    mock.guard.files.settings.max_response_bytes = 1;
    let error = mock.scan(Response, body).await.unwrap_err();
    assert!(error.to_string().contains("1 bytes"));
    let invalid = fixture("invalid").await;
    let json_error = invalid.scan(Request, body).await.unwrap_err();
    assert!(json_error.to_string().contains("JSON"));
}
