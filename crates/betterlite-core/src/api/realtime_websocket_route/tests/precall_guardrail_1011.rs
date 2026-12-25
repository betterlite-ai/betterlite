use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{entries, recorded, sent_event};
use crate::api::realtime_websocket_route::{
    PRE_CALL_REASON, RealtimeQuery, Rejection, reject_session,
};

// a nonempty value splits on commas and drops the empty names; an empty or absent value leaves the field unset
#[rstest]
#[case::ordered("guardrails=%20first,%20,second%20", Some(vec!["first", "second"]))]
#[case::only_separators("guardrails=%20,%20,", Some(Vec::new()))]
#[case::whitespace("guardrails=%20%20", Some(Vec::new()))]
#[case::empty("guardrails=", None)]
#[case::absent("model=realtime-a", None)]
fn the_guardrails_value_becomes_the_name_list(
    #[case] query: &str,
    #[case] expected: Option<Vec<&str>>,
) {
    let names = RealtimeQuery::parse(query).guardrail_names();
    let wanted = expected.map(|list| list.into_iter().map(str::to_owned).collect::<Vec<_>>());
    assert_eq!(names, wanted);
}

// the guardrail's text reaches the client as guardrail_error before the 1011 close and both releases
#[tokio::test]
async fn a_failed_pre_call_sends_the_error_then_closes_1011() {
    let (mut socket, releases, journal) = recorded();
    let failure = Rejection::PreCall { message: "blocked" };
    reject_session(&mut socket, &releases, failure)
        .await
        .unwrap();
    let recorded_entries = entries(&journal);
    assert_eq!(
        sent_event(&recorded_entries[0]),
        serde_json::from_str::<Json>(
            r#"{"type":"error","error":{"type":"guardrail_error","message":"blocked"}}"#
        )
        .unwrap()
    );
    assert_eq!(
        recorded_entries[1..],
        [
            format!("close 1011 {PRE_CALL_REASON}"),
            String::from("budget"),
            String::from("parallel"),
        ]
    );
}

// a client that is already gone still gets the close attempt, and both resources are released
#[tokio::test]
async fn a_failed_send_still_closes_and_releases() {
    let (mut socket, releases, journal) = recorded();
    socket.send_fails = true;
    let failure = Rejection::PreCall { message: "blocked" };
    reject_session(&mut socket, &releases, failure)
        .await
        .unwrap();
    assert_eq!(
        entries(&journal),
        [
            String::from("send failed"),
            format!("close 1011 {PRE_CALL_REASON}"),
            String::from("budget"),
            String::from("parallel"),
        ]
    );
}
