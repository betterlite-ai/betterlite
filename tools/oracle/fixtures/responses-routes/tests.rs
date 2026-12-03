#![cfg(test)]

use super::{StepCapture, StepCompare, compare_step};
use crate::http::Response;
use serde_json::{Value, json};

#[rstest::rstest]
#[case::output(json!({"output":"first"}), json!({"output":"second"}), "/output")]
#[case::usage(json!({"usage":{"total_tokens":5}}), json!({"usage":{"total_tokens":4}}), "/usage/total_tokens")]
#[case::events(json!(["created","completed"]), json!(["completed","created"]), "/0")]
#[case::failed_response(json!({"error":{"message":"first"}}), json!({"error":{"message":"second"}}), "/error/message")]
fn successful_bodies_compare_literally(
    #[case] first: Value,
    #[case] second: Value,
    #[case] pointer: &str,
) {
    let capture = |body| StepCapture {
        response: Response {
            status: 200,
            headers: Default::default(),
            body,
        },
        provider: Vec::new(),
        provider_total: 0,
    };
    let reference = capture(first);
    compare_step(0, &reference, &reference, &StepCompare::default()).unwrap();
    let difference =
        compare_step(0, &reference, &capture(second), &StepCompare::default()).unwrap_err();
    assert_eq!(difference.pointer, format!("/steps/0/response{pointer}"));
}

#[rstest::rstest]
#[case::success(200)]
#[case::error(400)]
fn explicit_ignores_preserve_error_policy(#[case] status: u16) {
    let capture = |id, message| StepCapture {
        response: Response {
            status,
            headers: Default::default(),
            body: json!({"id":id,"error":{"type":"invalid_request_error","param":null,"code":"400","message":message}}),
        },
        provider: Vec::new(),
        provider_total: 0,
    };
    let comparison: StepCompare = serde_json::from_value(json!({"ignore":[
        {"pointer":"/id","why":"randomized ciphertext"},
        {"pointer":"/error/message","why":"backend diagnostics"}
    ]}))
    .unwrap();
    compare_step(
        0,
        &capture("first", "one"),
        &capture("second", "two"),
        &comparison,
    )
    .unwrap();
    let mut changed = capture("second", "two");
    changed.response.body["error"]["code"] = json!("401");
    let difference = compare_step(0, &capture("first", "one"), &changed, &comparison).unwrap_err();
    assert_eq!(difference.pointer, "/steps/0/response/error/code");
    if status == 400 {
        compare_step(
            0,
            &capture("first", "one"),
            &capture("second", "two"),
            &StepCompare::default(),
        )
        .unwrap();
    }
}
