use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue};
use rstest::rstest;

use super::support::{
    EVENT_STREAM, Fixture, GuardedDeployment, RecordingHooks, Success, body_of, delta_frame,
    header_of, holds, object, pairs, registered, request, value,
};
use crate::passthrough_reply::buffered::buffered_reply;
use crate::passthrough_reply::error::ReplyError;
use crate::passthrough_reply::gate::post_call_guardrail_runs;
use crate::passthrough_reply::hooks::UpstreamView;

fn json_fixture(success: Success) -> Fixture {
    Fixture::new(
        request("openai", "/v1/responses"),
        RecordingHooks::answering(success, &[]),
    )
}

fn custom(entries: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, content) in entries {
        headers.insert(*name, HeaderValue::from_static(content));
    }
    headers
}

#[test]
fn buffered_gate_is_false_without_a_guardrail() {
    let callbacks = [registered(None)];
    let runs = post_call_guardrail_runs(&request("bedrock", "/converse"), None, &callbacks);
    assert!(!runs.unwrap());
}

#[test]
fn buffered_gate_asks_each_guardrail_for_post_call() {
    let data = object(r#"{"metadata": {"guardrails": ["pii"]}}"#);
    let callbacks = [registered(Some("other")), registered(Some("pii"))];
    assert!(post_call_guardrail_runs(&data, None, &callbacks).unwrap());
    let unlisted = [registered(Some("other"))];
    assert!(!post_call_guardrail_runs(&data, None, &unlisted).unwrap());
}

#[test]
fn buffered_gate_merges_the_deployment_guardrails_first() {
    let data = object(r#"{"metadata": {"model_info": {"id": "deployment-1"}}}"#);
    let router = GuardedDeployment {
        guardrails: value(r#"["deployment-guard"]"#),
    };
    let callbacks = [registered(Some("deployment-guard"))];
    assert!(post_call_guardrail_runs(&data, Some(&router), &callbacks).unwrap());
    assert!(!post_call_guardrail_runs(&data, None, &callbacks).unwrap());
}

#[tokio::test]
async fn buffered_gives_none_without_a_running_guardrail() {
    let fixture = json_fixture(Success::Echo);
    let headers = pairs(&[("content-type", "application/json")]);
    let upstream = UpstreamView {
        status: 200,
        headers: &headers,
    };
    let body = Bytes::from_static(b"{\"id\": 1}");
    let answer = buffered_reply(&fixture.scope(false), upstream, &body, &HeaderMap::new()).await;
    assert!(answer.unwrap().is_none());
    assert!(fixture.hooks.bodies().is_empty());
    assert!(fixture.hooks.header_statuses().is_empty());
}

#[rstest]
#[case::redirect(300, false)]
#[case::not_found(404, false)]
#[case::last_success(299, true)]
#[tokio::test]
async fn buffered_answers_only_below_300(#[case] status: u16, #[case] answered: bool) {
    let fixture = json_fixture(Success::Echo);
    let headers = pairs(&[("content-type", "application/json")]);
    let upstream = UpstreamView {
        status,
        headers: &headers,
    };
    let body = Bytes::from_static(b"{\"id\": 1}");
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &HeaderMap::new()).await;
    assert_eq!(answer.unwrap().is_some(), answered);
}

#[rstest]
#[case::plain_text("openai", "text/plain")]
#[case::event_stream_off_bedrock("openai", EVENT_STREAM)]
#[case::missing_content_type("bedrock", "")]
#[tokio::test]
async fn buffered_gives_none_for_other_content_types(
    #[case] provider: &str,
    #[case] content_type: &str,
) {
    let fixture = Fixture::new(
        request(provider, "/converse"),
        RecordingHooks::answering(Success::Echo, &[]),
    );
    let headers = pairs(&[("content-type", content_type)]);
    let upstream = UpstreamView {
        status: 200,
        headers: &headers,
    };
    let body = Bytes::from_static(b"{}");
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &HeaderMap::new()).await;
    assert!(answer.unwrap().is_none());
}

#[tokio::test]
async fn buffered_rewrites_an_event_stream() {
    let fixture = Fixture::new(
        request("bedrock", "/model/claude/converse"),
        RecordingHooks::answering(Success::Echo, &[]),
    );
    let headers = pairs(&[("Content-Type", EVENT_STREAM)]);
    let upstream = UpstreamView {
        status: 201,
        headers: &headers,
    };
    let body = Bytes::from(delta_frame("Hello"));
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &HeaderMap::new())
        .await
        .unwrap()
        .expect("an event stream is buffered");
    assert_eq!(answer.status().as_u16(), 201);
    assert_eq!(header_of(&answer, "content-type"), Some(EVENT_STREAM));
    let rewritten = body_of(answer).await;
    assert!(holds(&rewritten, "World"));
    assert_eq!(fixture.hook.calls(), 1);
    assert!(fixture.hooks.bodies().is_empty());
}

#[tokio::test]
async fn buffered_runs_success_json_on_a_json_body() {
    let fixture = json_fixture(Success::Answer(value(r#"{"answer": "changed"}"#)));
    let headers = pairs(&[("content-type", "application/json; charset=utf-8")]);
    let upstream = UpstreamView {
        status: 200,
        headers: &headers,
    };
    let body = Bytes::from_static(b"{\"answer\": \"original\"}");
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &HeaderMap::new())
        .await
        .unwrap()
        .expect("a JSON body is buffered");
    assert_eq!(
        fixture.hooks.bodies(),
        vec![value(r#"{"answer": "original"}"#)]
    );
    assert_eq!(
        body_of(answer).await,
        Bytes::from_static(b"{\"answer\":\"changed\"}")
    );
}

#[rstest]
#[case::bad_json(Success::Echo, b"{not json".as_slice())]
#[case::bad_utf8(Success::Echo, b"\xff\xfe".as_slice())]
#[case::list_answer(Success::Answer(value(r#"["not", "an", "object"]"#)), b"{\"a\": 1}".as_slice())]
#[case::text_answer(Success::Answer(value(r#""text""#)), b"{\"a\": 1}".as_slice())]
#[tokio::test]
async fn buffered_keeps_the_original_bytes(#[case] success: Success, #[case] raw: &[u8]) {
    let fixture = json_fixture(success);
    let headers = pairs(&[("content-type", "application/json")]);
    let upstream = UpstreamView {
        status: 200,
        headers: &headers,
    };
    let body = Bytes::copy_from_slice(raw);
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &HeaderMap::new())
        .await
        .unwrap()
        .expect("a JSON content type is buffered");
    assert_eq!(header_of(&answer, "content-type"), Some("application/json"));
    assert_eq!(body_of(answer).await, body);
}

#[tokio::test]
async fn buffered_lays_the_hook_headers_over_upstream_and_custom() {
    let fixture = Fixture::new(
        request("openai", "/v1/responses"),
        RecordingHooks::answering(Success::Echo, &[("x-layer", "hook")]),
    );
    let headers = pairs(&[
        ("content-type", "application/json"),
        ("x-layer", "upstream"),
        ("x-upstream", "kept"),
        ("server", "dropped"),
    ]);
    let upstream = UpstreamView {
        status: 200,
        headers: &headers,
    };
    let body = Bytes::from_static(b"{}");
    let custom_headers = custom(&[("x-layer", "custom"), ("x-litellm-call-id", "call-1")]);
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &custom_headers)
        .await
        .unwrap()
        .expect("a JSON body is buffered");
    assert_eq!(header_of(&answer, "x-layer"), Some("hook"));
    assert_eq!(header_of(&answer, "x-upstream"), Some("kept"));
    assert_eq!(header_of(&answer, "x-litellm-call-id"), Some("call-1"));
    assert_eq!(header_of(&answer, "server"), None);
    assert_eq!(fixture.hooks.header_statuses(), vec![200]);
}

#[tokio::test]
async fn buffered_raises_what_success_json_raises() {
    let fixture = json_fixture(Success::Raise);
    let headers = pairs(&[("content-type", "application/json")]);
    let upstream = UpstreamView {
        status: 200,
        headers: &headers,
    };
    let body = Bytes::from_static(b"{}");
    let answer = buffered_reply(&fixture.scope(true), upstream, &body, &HeaderMap::new()).await;
    assert!(matches!(answer, Err(ReplyError::Hook(_))));
}
