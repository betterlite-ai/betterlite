#![cfg(test)]

use std::io::{self, BufRead, Cursor, Read, Seek, SeekFrom};

use rstest::rstest;

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};
use crate::api::file_batch_guardrails::record_json::RecordJson;
use crate::api::file_batch_guardrails::record_json::dumps::{Rendering, dumps};
use crate::api::file_upload_routing::first_record::{
    decode_file_first_record, first_stream_record, record_model,
};

fn decoded(bytes: &[u8]) -> Option<String> {
    decode_file_first_record(bytes, &ApiLimits::default())
        .unwrap()
        .map(|record| dumps(&record, Rendering::AsRead))
}

#[rstest]
#[case::skips_blank_lines(b"\n \t\x0b\x0c\r\n{\"a\":1}\n{\"b\":2}\n", Some(r#"{"a":1}"#))]
#[case::carriage_return_ends_a_line(b"{\"a\":1}\r{\"b\":2}", Some(r#"{"a":1}"#))]
#[case::utf8_bom(b"\xef\xbb\xbf{\"a\":1}\n", Some(r#"{"a":1}"#))]
#[case::utf16_le_bom(b"\xff\xfe{\x00}\x00", Some("{}"))]
#[case::scalar_stays_a_scalar(b"  42  \n{}", Some("42"))]
#[case::list_stays_a_list(b"[1,2]\n", Some("[1,2]"))]
#[case::empty_input(b"", None)]
#[case::only_blank_lines(b"\n\r\n  \n", None)]
#[case::malformed_json(b"{\"a\":\n{}", None)]
#[case::invalid_encoding(b"{\"a\":\"\xff\"}", None)]
fn picks_the_first_nonblank_record(#[case] bytes: &[u8], #[case] expected: Option<&str>) {
    assert_eq!(decoded(bytes).as_deref(), expected);
}

#[test]
fn the_json_limit_bounds_the_whole_file() {
    let limits = ApiLimits {
        max_json_bytes: 4,
        max_event_bytes: 4,
        max_items: 1,
    };
    let error = decode_file_first_record(b"{\"a\":1}", &limits).unwrap_err();
    assert!(matches!(
        error,
        ApiLimitError::JsonTooLarge {
            observed: 7,
            limit: 4
        }
    ));
}

#[test]
fn a_stream_reads_from_zero_and_is_rewound() {
    let mut stream = Cursor::new(b"\n{\"body\":{\"model\":\"m\"}}\n{\"x\":1}\n".to_vec());
    stream.set_position(5);
    let record = first_stream_record(&mut stream).unwrap();
    assert_eq!(
        dumps(&record, Rendering::AsRead),
        r#"{"body":{"model":"m"}}"#
    );
    assert_eq!(stream.position(), 0);
}

// a stream whose reads fail after the first rewind, so the error comes before the second rewind
struct FailingRead {
    seeks: usize,
}

impl Read for FailingRead {
    fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("read failed"))
    }
}

impl BufRead for FailingRead {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Err(io::Error::other("read failed"))
    }

    fn consume(&mut self, _amount: usize) {}
}

impl Seek for FailingRead {
    fn seek(&mut self, _position: SeekFrom) -> io::Result<u64> {
        self.seeks = self.seeks.saturating_add(1);
        Ok(0)
    }
}

#[test]
fn a_read_failure_is_none_and_skips_the_second_rewind() {
    let mut stream = FailingRead { seeks: 0 };
    assert_eq!(first_stream_record(&mut stream), None);
    assert_eq!(stream.seeks, 1);
}

#[rstest]
#[case::object_body(r#"{"body":{"model":"gpt"}}"#, Some(r#""gpt""#))]
#[case::model_is_not_coerced(r#"{"body":{"model":7}}"#, Some("7"))]
#[case::null_model(r#"{"body":{"model":null}}"#, None)]
#[case::string_body(r#"{"body":"gpt"}"#, None)]
#[case::missing_body(r#"{"model":"gpt"}"#, None)]
fn reads_the_model_only_from_an_object_body(#[case] record: &str, #[case] expected: Option<&str>) {
    let parsed = decode_file_first_record(record.as_bytes(), &ApiLimits::default())
        .unwrap()
        .unwrap();
    let RecordJson::Object(members) = parsed else {
        panic!("the record is an object");
    };
    let model = record_model(&members).map(|model| dumps(model, Rendering::AsRead));
    assert_eq!(model.as_deref(), expected);
}
