use rstest::rstest;

use super::{
    BODY, PATH, error_body, error_param_is_null, error_text, exchange, harness, indices, request,
    response,
};

#[rstest]
#[case::v2("/v2/rerank")]
#[case::v1("/v1/rerank")]
#[case::bare("/rerank")]
#[tokio::test]
async fn aliases_each_answer_200_with_results_in_provider_order(#[case] path: &str) {
    let ones = std::collections::BTreeMap::new();
    let fixture = harness(Ok(response(ones)), None);
    let (status, _headers, bytes) = exchange(fixture.state, request(path, BODY, None)).await;
    assert_eq!(status, 200, "the {path} alias answers");
    assert_eq!(indices(&bytes), vec![1, 0], "the provider's order survives");
    assert_eq!(
        fixture
            .recorder
            .events()
            .iter()
            .filter(|event| *event == "arerank")
            .count(),
        1
    );
}

#[tokio::test]
async fn query_parameters_do_not_change_the_arguments() {
    let fixture = harness(Ok(response(std::collections::BTreeMap::new())), None);
    let with_top_n =
        r#"{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a","b"],"top_n":1}"#;
    let (status, _headers, _bytes) = exchange(
        fixture.state,
        request("/v1/rerank?top_n=3", with_top_n, None),
    )
    .await;
    assert_eq!(status, 200);
    let events = fixture.recorder.events();
    assert!(events.iter().any(|event| event == "arerank-top-n:Some(1)"));
}

#[tokio::test]
async fn missing_query_answers_the_mapped_internal_error() {
    let fixture = harness(Ok(response(std::collections::BTreeMap::new())), None);
    let body = r#"{"model":"cohere/rerank-english-v3.0","documents":["a"]}"#;
    let (status, _headers, bytes) = exchange(fixture.state, request(PATH, body, None)).await;
    assert_eq!(status, 500);
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "type"), "internal_server_error");
    assert!(error_param_is_null(&error));
    assert_eq!(error_text(&error, "code"), "500");
    let events = fixture.recorder.events();
    assert!(!events.iter().any(|event| event == "arerank"));
    assert!(events.iter().any(|event| event.starts_with("failure:")));
}

#[tokio::test]
async fn malformed_json_answers_internal_error_without_dispatch() {
    let fixture = harness(Ok(response(std::collections::BTreeMap::new())), None);
    let (status, _headers, bytes) = exchange(fixture.state, request(PATH, "{", None)).await;
    assert_eq!(status, 500);
    assert_eq!(
        error_text(&error_body(&bytes), "type"),
        "internal_server_error"
    );
    assert!(
        !fixture
            .recorder
            .events()
            .iter()
            .any(|event| event == "arerank")
    );
}

#[tokio::test]
async fn json_array_is_not_a_rerank_body() {
    let fixture = harness(Ok(response(std::collections::BTreeMap::new())), None);
    let (status, _headers, bytes) = exchange(fixture.state, request(PATH, "[]", None)).await;
    assert_eq!(status, 500);
    assert_eq!(error_text(&error_body(&bytes), "code"), "500");
}

#[tokio::test]
async fn unknown_body_fields_reach_the_kwargs() {
    let fixture = harness(Ok(response(std::collections::BTreeMap::new())), None);
    let body = r#"{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a"],"metadata":{"team":"t"},"litellm_call_id":"spoofed"}"#;
    let (status, _headers, _bytes) = exchange(fixture.state, request(PATH, body, None)).await;
    assert_eq!(status, 200);
    let events = fixture.recorder.events();
    assert!(events.iter().any(|event| event == "arerank-metadata:true"));
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("arerank-call-id:") && !event.ends_with("spoofed")),
        "the trusted call id replaces the body's"
    );
}
