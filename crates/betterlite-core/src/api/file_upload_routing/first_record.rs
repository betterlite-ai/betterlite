use std::io::{BufRead, Seek};

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimitError, ApiLimits, JsonBoundary};
use crate::api::file_batch_guardrails::lines::iter_lines;
use crate::api::file_batch_guardrails::record_json::decode::line_code_points;
use crate::api::file_batch_guardrails::record_json::parse::parse;
use crate::api::file_batch_guardrails::record_json::text::RecordText;
use crate::api::file_batch_guardrails::record_json::{RecordJson, RecordObject};
use crate::api::file_upload_validation::batch::ByteLines;

// what bytes.strip() drops, the vertical tab and form feed included
const STRIP: [u8; 6] = [b' ', b'\t', b'\n', b'\r', 0x0B, 0x0C];

// get_first_json_object over bytes: the first line splitlines gives that strip leaves non-empty
pub fn decode_file_first_record(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<Option<RecordJson>, ApiLimitError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    let mut lines = ByteLines { rest: bytes };
    Ok(lines
        .find(|line| line.iter().any(|byte| !STRIP.contains(byte)))
        .and_then(load_value))
}

// the stream form rewinds, reads lazily to the first non-blank line, rewinds again, and any failure on the way is None
pub fn first_stream_record<Source>(source: &mut Source) -> Option<RecordJson>
where
    Source: BufRead + Seek,
{
    source.rewind().ok()?;
    let first = iter_lines(&mut *source).next().transpose().ok()?;
    source.rewind().ok()?;
    load_value(&first?.bytes)
}

// get_model_from_json_obj: body.model as written, only when body is an object
#[must_use]
pub fn record_model(record: &RecordObject) -> Option<&RecordJson> {
    let body = record.get(&RecordText::from("body"))?.as_object()?;
    body.get(&RecordText::from("model"))
        .filter(|model| **model != RecordJson::Null)
}

// json.loads(line.strip()): bytes sniff their own encoding, and any value, not only an object, comes back
fn load_value(line: &[u8]) -> Option<RecordJson> {
    let start = line.iter().position(|byte| !STRIP.contains(byte))?;
    let end = line.iter().rposition(|byte| !STRIP.contains(byte))?;
    parse(&line_code_points(line.get(start..=end)?)?).ok()
}
