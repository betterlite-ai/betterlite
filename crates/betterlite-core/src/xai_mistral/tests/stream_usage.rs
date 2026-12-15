#![cfg(test)]
use betterlite_models::decisions::Json;
use betterlite_openai::xai_responses::{restate_stream_event, restates_terminal_event};
use indexmap::IndexMap;
use rstest::rstest;

fn event(kind: &str) -> IndexMap<String, Json> {
    let text = format!(
        r#"{{"type":"{kind}","response":{{"id":"resp-1","created_at":7,"output":[],"usage":{{"input_tokens":1,"output_tokens":2,"total_tokens":3,"cost_in_usd_ticks":5000000000}}}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

// XAIResponsesAPIConfig.transform_streaming_response restates a terminal xAI event's ticks as the usage cost
#[rstest]
#[case::completed("xai", true, "response.completed", Some(0.5_f64))]
#[case::incomplete("xai", true, "response.incomplete", Some(0.5_f64))]
#[case::failed("xai", true, "response.failed", Some(0.5_f64))]
#[case::not_terminal("xai", false, "response.created", None)]
#[case::other_provider("openai", true, "response.completed", None)]
fn only_xai_terminal_events_restate_the_reported_ticks(
    #[case] provider: &str,
    #[case] terminal: bool,
    #[case] kind: &str,
    #[case] expected: Option<f64>,
) {
    let mut body = event(kind);
    restate_stream_event(provider, terminal, &mut body).unwrap();
    assert_eq!(
        serde_json::to_value(body).unwrap()["response"]["usage"]["cost"].as_f64(),
        expected,
        "{provider} {kind}"
    );
}

// a terminal payload that fails its model stays a dict, which the stream keeps as sent
#[test]
fn a_lax_terminal_event_keeps_its_fields_as_sent() {
    let mut body = serde_json::from_str::<IndexMap<String, Json>>(
        r#"{"type":"response.completed","response":{"usage":{"cost_in_usd_ticks":5000000000}}}"#,
    )
    .unwrap();
    restate_stream_event("xai", true, &mut body).unwrap();
    let sent = serde_json::to_value(body).unwrap();
    assert!(sent["response"]["usage"].get("cost").is_none(), "{sent}");
}

// XAIResponsesAPIConfig.transform_streaming_response restates only completed, incomplete and failed events
#[rstest]
#[case::completed(Some("response.completed"), true)]
#[case::incomplete(Some("response.incomplete"), true)]
#[case::failed(Some("response.failed"), true)]
#[case::created(Some("response.created"), false)]
#[case::delta(Some("response.output_text.delta"), false)]
#[case::missing(None, false)]
fn only_completed_incomplete_and_failed_events_are_terminal(
    #[case] kind: Option<&str>,
    #[case] expected: bool,
) {
    let payload = kind.map(str::to_owned).map(Json::Text);
    assert_eq!(
        restates_terminal_event(payload.as_ref()),
        expected,
        "{kind:?}"
    );
}

// a type field that is not a string is not a terminal event
#[test]
fn a_non_text_event_type_is_not_terminal() {
    assert!(!restates_terminal_event(Some(&Json::Bool(true))));
}
