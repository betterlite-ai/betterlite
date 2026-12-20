#![cfg(test)]

use std::fs;
use std::str;

use betterlite_streaming::stream_chunk_shaping::records::JsonValue;
use rstest::rstest;

use super::{DecodeError, StreamLine, decode_stream_line};

#[rstest]
#[case::bare(r#"{"choices":[{"delta":{"content":"hi"}}]}"#)]
#[case::prefixed("data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\r\n")]
#[case::no_space("data:{\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}")]
fn object_line(#[case] line: &str) {
    let StreamLine::Chunk(value) = decode_stream_line(line).unwrap() else {
        panic!("an object must produce a chunk");
    };
    let expected: JsonValue =
        serde_json::from_str(r#"{"choices":[{"delta":{"content":"hi"}}]}"#).unwrap();
    assert_eq!(*value, expected);
}

#[rstest]
#[case::empty("")]
#[case::whitespace(" \r\n\t")]
#[case::empty_data("data: \t")]
#[case::null("data: null")]
#[case::array("[]")]
#[case::number("7")]
#[case::boolean("true")]
#[case::string(r#""[DONE]""#)]
fn skipped_line(#[case] line: &str) {
    assert!(matches!(
        decode_stream_line(line).unwrap(),
        StreamLine::Skip
    ));
}

#[rstest]
#[case::bare("[DONE]")]
#[case::prefixed("data: [DONE]\r\n")]
#[case::no_space("data:[DONE]")]
fn finished_line(#[case] line: &str) {
    assert!(matches!(decode_stream_line(line).unwrap(), StreamLine::End));
}

#[rstest]
#[case::truncated("data: {\"choices\":")]
#[case::invalid("data: invalid")]
#[case::wrong_prefix("event: message")]
fn invalid_line(#[case] line: &str) {
    let error = decode_stream_line(line).unwrap_err();
    assert!(matches!(error, DecodeError::Json { .. }));
}

#[test]
fn replays_the_oobabooga_stream_line_corpus() {
    let seen = fs::read_dir("fuzz/corpus/oobabooga_stream_line")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .inspect(|path| {
            let bytes = fs::read(path).unwrap();
            if let Ok(line) = str::from_utf8(&bytes) {
                let _decoded = decode_stream_line(line);
            }
        })
        .count();
    assert!(seen > 0_usize);
}
