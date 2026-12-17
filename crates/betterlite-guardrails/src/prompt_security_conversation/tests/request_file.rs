#![cfg(test)]

use axum::http::StatusCode;
use std::collections::BTreeMap;

use super::support::Vendor;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_base::failure::GuardrailFailure;
use rstest::rstest;
use serde_json::from_str;

#[tokio::test]
async fn scans_both_with_alias() {
    let mock = Vendor {
        reply: "{}".to_owned(),
        choices: BTreeMap::new(),
        poll: r#"{"status":"done","metadata":{"action":"allow"}}"#,
        status: StatusCode::OK,
    }
    .start()
    .await;
    let inputs = from_str(r#"{"structured_messages":[{"role":"tool","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}]}],"images":["data:image/png;base64,Qg=="]}"#).unwrap();
    let mut data = from_str(r#"{"metadata":{"user_api_key_alias":"image-user"}}"#).unwrap();
    mock.guard
        .apply_guardrail(inputs, &mut data, Request, None)
        .await
        .unwrap();
    let files = mock.files.lock().unwrap();
    assert_eq!(files.len(), 4);
    assert!(
        files
            .iter()
            .all(|headers| headers["x-litellm-key-alias"] == "image-user")
    );
    drop(files);
    assert!(mock.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::standalone(r#"{"texts":["ok"],"images":["data:image/png;base64,QQ=="]}"#)]
#[case::embedded(r#"{"structured_messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}]}]}"#)]
#[tokio::test]
async fn blocks_before_protect(#[case] input: &str) {
    let mock = Vendor {
        reply: "{}".to_owned(),
        choices: BTreeMap::new(),
        poll: r#"{"status":"done","metadata":{"action":"block","violations":["image"]}}"#,
        status: StatusCode::OK,
    }
    .start()
    .await;
    let failure = mock.scan(Request, input).await.unwrap_err();
    assert!(matches!(
        failure,
        GuardrailFailure::Http { status: 400, .. }
    ));
    assert!(failure.to_string().contains("Violations: image"));
    assert!(mock.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn protects_sanitized_content() {
    let mut mock = Vendor {
        reply: "{}".to_owned(),
        choices: BTreeMap::new(),
        poll: r#"{"status":"done","content":"B","metadata":{"action":"modify"}}"#,
        status: StatusCode::OK,
    }
    .start()
    .await;
    mock.guard.files.settings.block_on_file_modify = false;
    let input = r#"{"structured_messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}]}]}"#;
    let output = mock.scan(Request, input).await.unwrap();
    assert_eq!(output, from_str(input).unwrap());
    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls[0].payload,from_str(r#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,Qg=="}}]}],"user":null,"system_prompt":null}"#).unwrap());
}
