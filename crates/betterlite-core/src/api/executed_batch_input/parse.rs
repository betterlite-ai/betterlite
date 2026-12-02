use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;

use crate::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, EventBoundary, ItemsBoundary, JsonBoundary,
};

use super::BatchInputLine;
use super::decode::DecodeError;
use super::decode_executed_batch_input;
use super::row::batch_error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum BatchEndpoint {
    #[serde(rename = "/v1/chat/completions")]
    ChatCompletions,
    #[serde(rename = "/v1/embeddings")]
    Embeddings,
    #[serde(rename = "/v1/completions")]
    Completions,
    #[serde(rename = "/v1/responses")]
    Responses,
}

impl BatchEndpoint {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/v1/chat/completions",
            Self::Embeddings => "/v1/embeddings",
            Self::Completions => "/v1/completions",
            Self::Responses => "/v1/responses",
        }
    }
}

const BATCH_ENDPOINTS: [BatchEndpoint; 4] = [
    BatchEndpoint::ChatCompletions,
    BatchEndpoint::Embeddings,
    BatchEndpoint::Completions,
    BatchEndpoint::Responses,
];

// TypeAdapter(BatchEndpoint).validate_python: anything off the four routes is a 400 ProxyException
pub fn validate_endpoint(endpoint: Option<&str>) -> Result<BatchEndpoint, Box<ProxyException>> {
    let Some(name) = endpoint else {
        return Err(Box::new(batch_error(
            400,
            "endpoint None is not supported for a LiteLLM-executed batch",
        )));
    };
    let Some(found) = BATCH_ENDPOINTS
        .iter()
        .copied()
        .find(|known| known.as_str() == name)
    else {
        return Err(Box::new(batch_error(
            400,
            &format!("endpoint {name:?} is not supported for a LiteLLM-executed batch"),
        )));
    };
    Ok(found)
}

// The row-level safety gate is injected: the proxy passes is_request_body_safe, tests script it
pub trait BodyRejection {
    fn reject(&self, body: &JsonObject) -> Option<String>;
}

// _accept_every_body: the parser's default rejection admits every body; the runner injects the safety scan
#[derive(Debug, Clone, Copy)]
pub struct AcceptEveryBody;

impl BodyRejection for AcceptEveryBody {
    fn reject(&self, _body: &JsonObject) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidBatchInput {
    pub line_number: Option<usize>,
    pub reason: String,
}

impl InvalidBatchInput {
    #[must_use]
    pub fn describe(&self) -> String {
        self.line_number.map_or_else(
            || self.reason.clone(),
            |number| format!("line {number}: {}", self.reason),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedBatchInput {
    Lines(Vec<BatchInputLine>),
    Invalid(InvalidBatchInput),
}

enum ParseLineError {
    Invalid(InvalidBatchInput),
    Limit(ApiLimitError),
}

pub fn parse_batch_input(
    content: &[u8],
    endpoint: BatchEndpoint,
    reject_body: &dyn BodyRejection,
    limits: &ApiLimits,
) -> Result<ParsedBatchInput, ApiLimitError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: content.len(),
    }))?;
    let mut lines = Vec::new();
    for (index, raw) in split_lines(content).into_iter().enumerate() {
        if raw.iter().all(|byte| STRIPPED.contains(byte)) {
            continue;
        }
        let line_number = index.saturating_add(1);
        limits.check(ApiBoundariesInput::Event(EventBoundary {
            known_bytes: raw.len(),
        }))?;
        limits.check(ApiBoundariesInput::Items(ItemsBoundary {
            known_count: lines.len().saturating_add(1),
        }))?;
        match parse_line(line_number, raw, endpoint, reject_body, limits) {
            Ok(line) => lines.push(line),
            Err(ParseLineError::Invalid(invalid)) => return Ok(ParsedBatchInput::Invalid(invalid)),
            Err(ParseLineError::Limit(error)) => return Err(error),
        }
    }
    if lines.is_empty() {
        return Ok(ParsedBatchInput::Invalid(InvalidBatchInput {
            line_number: None,
            reason: "the input file has no requests".to_owned(),
        }));
    }
    if let Some(duplicate) = first_duplicate(&lines) {
        return Ok(ParsedBatchInput::Invalid(InvalidBatchInput {
            line_number: None,
            reason: format!("custom_id {duplicate:?} is used more than once"),
        }));
    }
    Ok(ParsedBatchInput::Lines(lines))
}

fn parse_line(
    line_number: usize,
    raw: &[u8],
    endpoint: BatchEndpoint,
    reject_body: &dyn BodyRejection,
    limits: &ApiLimits,
) -> Result<BatchInputLine, ParseLineError> {
    let line = match decode_executed_batch_input(raw, limits) {
        Ok(line) => line,
        Err(DecodeError::Limit(error)) => return Err(ParseLineError::Limit(error)),
        Err(DecodeError::Invalid { reason, .. }) => {
            return Err(ParseLineError::Invalid(InvalidBatchInput {
                line_number: Some(line_number),
                reason,
            }));
        }
    };
    if line.url != endpoint.as_str() {
        let reason = format!(
            "url {:?} does not match the batch endpoint {:?}",
            line.url,
            endpoint.as_str()
        );
        return Err(ParseLineError::Invalid(InvalidBatchInput {
            line_number: Some(line_number),
            reason,
        }));
    }
    if requests_streaming(line.body.get("stream")) {
        return Err(ParseLineError::Invalid(InvalidBatchInput {
            line_number: Some(line_number),
            reason: "streaming requests are not supported in a batch".to_owned(),
        }));
    }
    let Some(reason) = reject_body.reject(&line.body) else {
        return Ok(line);
    };
    Err(ParseLineError::Invalid(InvalidBatchInput {
        line_number: Some(line_number),
        reason,
    }))
}

// The row asks for a stream exactly when the source's bare if accepts its stream value
fn requests_streaming(value: Option<&Json>) -> bool {
    match value {
        Some(Json::Bool(flag)) => *flag,
        Some(Json::Number(number)) => number.as_f64().is_some_and(|real| real != 0.0_f64),
        Some(Json::Text(text)) => !text.is_empty(),
        Some(Json::List(items)) => !items.is_empty(),
        Some(Json::Object(fields)) => !fields.is_empty(),
        Some(Json::Null) | None => false,
    }
}

fn first_duplicate(lines: &[BatchInputLine]) -> Option<String> {
    let mut custom_ids: Vec<&str> = lines.iter().map(|line| line.custom_id.as_str()).collect();
    custom_ids.sort_unstable();
    let mut duplicate = None;
    for pair in custom_ids.windows(2) {
        if let [first, second] = pair
            && first == second
        {
            duplicate = Some((*first).to_owned());
            break;
        }
    }
    duplicate
}

// bytes.strip() drops these bytes, so a line made only of them is blank
const STRIPPED: [u8; 6] = [b' ', b'\t', b'\n', b'\r', 0x0b, 0x0c];

// Python bytes.splitlines breaks only on \r and \n, folding a \r\n pair into one boundary
fn split_lines(content: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0_usize;
    let mut position = 0_usize;
    while let Some(byte) = content.get(position).copied() {
        if !matches!(byte, b'\n' | b'\r') {
            position = position.saturating_add(1);
            continue;
        }
        if let Some(line) = content.get(start..position) {
            lines.push(line);
        }
        let after = position.saturating_add(1);
        position = if byte == b'\r' && content.get(after) == Some(&b'\n') {
            after.saturating_add(1)
        } else {
            after
        };
        start = position;
    }
    let tail = content.get(start..).unwrap_or_default();
    if !tail.is_empty() {
        lines.push(tail);
    }
    lines
}
