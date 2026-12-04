use betterlite_streaming::stream_chunk_shaping::records::JsonValue;

mod tests;

#[derive(Debug)]
pub enum StreamLine {
    Chunk(Box<JsonValue>),
    Skip,
    End,
}

pub fn decode_stream_line(line: &str) -> Result<StreamLine, DecodeError> {
    let payload = line.strip_prefix("data:").unwrap_or(line).trim();
    if payload.is_empty() {
        return Ok(StreamLine::Skip);
    }
    if payload == "[DONE]" {
        return Ok(StreamLine::End);
    }
    let value: JsonValue = serde_json::from_str(payload)?;
    if matches!(value, JsonValue::Object(_)) {
        return Ok(StreamLine::Chunk(Box::new(value)));
    }
    Ok(StreamLine::Skip)
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("the Oobabooga stream line is not valid JSON: {source}")]
    Json {
        #[from]
        source: serde_json::Error,
    },
}
