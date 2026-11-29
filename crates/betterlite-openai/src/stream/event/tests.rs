#![cfg(test)]

use rstest::rstest;

use crate::stream::event::{ProviderError, StreamEvent, parse_event};

#[rstest]
#[case::rate_limit(b"{\"error\":{\"message\":\"slow down\",\"code\":429}}", ProviderError { message: String::from("slow down"), status_code: 429 })]
#[case::client_error(b"{\"error\":{\"message\":\"bad\",\"code\":400}}", ProviderError { message: String::from("bad"), status_code: 400 })]
#[case::server_error_upper(b"{\"error\":{\"message\":\"gone\",\"code\":599}}", ProviderError { message: String::from("gone"), status_code: 599 })]
#[case::code_above_range(b"{\"error\":{\"message\":\"wide\",\"code\":600}}", ProviderError { message: String::from("wide"), status_code: 500 })]
#[case::code_below_range(b"{\"error\":{\"message\":\"low\",\"code\":399}}", ProviderError { message: String::from("low"), status_code: 500 })]
#[case::code_not_an_integer(b"{\"error\":{\"message\":\"text\",\"code\":\"400\"}}", ProviderError { message: String::from("text"), status_code: 500 })]
#[case::no_code(b"{\"error\":{\"message\":\"plain\"}}", ProviderError { message: String::from("plain"), status_code: 500 })]
#[case::message_is_not_text(b"{\"error\":{\"message\":{\"nested\":true},\"code\":503}}", ProviderError { message: String::from("{\"message\":{\"nested\":true},\"code\":503}"), status_code: 503 })]
#[case::error_is_text(b"{\"error\":\"upstream said no\"}", ProviderError { message: String::from("upstream said no"), status_code: 500 })]
#[case::error_is_true(b"{\"error\":true}", ProviderError { message: String::from("true"), status_code: 500 })]
#[case::error_is_false(b"{\"error\":false}", ProviderError { message: String::from("false"), status_code: 500 })]
#[case::error_is_zero(b"{\"error\":0}", ProviderError { message: String::from("0"), status_code: 500 })]
#[case::error_is_empty_text(b"{\"error\":\"\"}", ProviderError { message: String::new(), status_code: 500 })]
#[case::error_is_empty_list(b"{\"error\":[]}", ProviderError { message: String::from("[]"), status_code: 500 })]
#[case::error_is_empty_object(b"{\"error\":{}}", ProviderError { message: String::from("{}"), status_code: 500 })]
fn stream_error_events_are_typed(#[case] payload: &[u8], #[case] expected: ProviderError) {
    assert_eq!(
        parse_event(payload, "gpt-4o", true).unwrap(),
        Some(StreamEvent::Error(expected))
    );
}

#[rstest]
#[case::null(b"{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"group\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}],\"error\":null}")]
#[case::absent(b"{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"group\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}")]
fn stream_ignores_a_null_error(#[case] payload: &[u8]) {
    let event = parse_event(payload, "gpt-4o", true).unwrap().unwrap();
    let StreamEvent::Chunk(chunk) = event else {
        panic!("a null error must leave the chunk to the client");
    };
    assert_eq!(
        chunk
            .choices
            .first()
            .expect("one choice")
            .delta
            .content
            .as_deref(),
        Some("hi")
    );
}

#[rstest]
#[case::other_payload(b"\"text\"")]
#[case::top_level_null(b"null")]
#[case::top_level_list(b"[]")]
fn non_object_payloads_are_chunk_errors(#[case] payload: &[u8]) {
    parse_event(payload, "gpt-4o", true).unwrap_err();
}

#[test]
fn a_stream_error_wins_over_chunk_parsing() {
    let payload = b"{\"error\":{\"message\":\"boom\"},\"choices\":[]}";
    let event = parse_event(payload, "gpt-4o", true).unwrap().unwrap();
    assert!(matches!(event, StreamEvent::Error(_)));
}

#[test]
fn a_plain_chunk_parses_as_a_chunk() {
    let payload = b"{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"group\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}";
    let event = parse_event(payload, "gpt-4o", true).unwrap().unwrap();
    let StreamEvent::Chunk(chunk) = event else {
        panic!("a plain chunk must not become an error event");
    };
    assert_eq!(chunk.model, "gpt-4o");
}

#[test]
fn a_non_json_event_is_a_chunk_error() {
    parse_event(b"[DONE]", "gpt-4o", true).unwrap_err();
}
