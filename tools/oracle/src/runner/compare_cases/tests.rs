#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use serde_json::Value;

use super::failure_lines;
use crate::http::Response;
use betterlite_oracle_runner::mock::ProviderRequest;

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn response(model: &str) -> Response {
    Response {
        status: 200,
        headers: BTreeMap::from([("x-model".to_owned(), model.to_owned())]),
        body: parsed(&format!(
            r#"{{"model": "{model}", "choices": [{{"index": 0}}]}}"#
        )),
    }
}

fn request(model: &str) -> ProviderRequest {
    ProviderRequest {
        method: "POST".to_owned(),
        path: format!("/v1/{model}"),
        headers: BTreeMap::from([("x-model".to_owned(), model.to_owned())]),
        body: parsed(&format!(r#"{{"model": "{model}"}}"#)),
    }
}

fn lines_at(pointer: &str) -> Vec<String> {
    let litellm = [response("left-0"), response("left-1")];
    let betterlite = [response("right-0"), response("right-1")];
    let litellm_requests = [request("left")];
    let betterlite_requests = [request("right")];
    failure_lines(
        "case",
        pointer,
        (
            &litellm,
            &betterlite,
            &litellm_requests,
            &betterlite_requests,
        ),
    )
}

#[rstest]
#[case::body("/model", "\"left-0\"", "\"right-0\"")]
#[case::nested_body("/choices/0/index", "0", "0")]
#[case::status("/status", "200", "200")]
#[case::header("/headers/x-model", "\"left-0\"", "\"right-0\"")]
#[case::step_body("/steps/1/model", "\"left-1\"", "\"right-1\"")]
#[case::step_status("/steps/0/status", "200", "200")]
#[case::upstream_target("/upstream/0", "\"POST /v1/left\"", "\"POST /v1/right\"")]
#[case::upstream_body("/upstream/0/body/model", "\"left\"", "\"right\"")]
#[case::upstream_header("/upstream/0/headers/x-model", "\"left\"", "\"right\"")]
fn a_failure_shows_each_side_at_the_pointer(
    #[case] pointer: &str,
    #[case] litellm: &str,
    #[case] betterlite: &str,
) {
    assert_eq!(
        lines_at(pointer),
        [
            format!("FAIL case: {pointer}"),
            format!("     litellm: {litellm}"),
            format!("     betterlite: {betterlite}"),
        ]
    );
}

#[rstest]
#[case::absent_field("/missing")]
#[case::absent_step("/steps/2/model")]
#[case::absent_request("/upstream/1/body")]
#[case::multipart_part("/upstream/0/parts/1/filename")]
#[case::bad_index("/steps/x/model")]
fn a_pointer_neither_side_answers_keeps_the_fail_line_alone(#[case] pointer: &str) {
    assert_eq!(lines_at(pointer), [format!("FAIL case: {pointer}")]);
}

#[test]
fn a_long_value_is_cut_at_300_characters() {
    let long = "x".repeat(400);
    let litellm = [response(&long)];
    let lines = failure_lines("case", "/model", (&litellm, &[], &[], &[]));
    assert_eq!(
        lines,
        [
            "FAIL case: /model".to_owned(),
            format!("     litellm: \"{}", "x".repeat(299)),
        ]
    );
}
