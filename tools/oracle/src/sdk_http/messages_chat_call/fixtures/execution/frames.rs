use std::str::from_utf8;

use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_core::api::messages_chat_transform::stream::StreamOutput;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::sdk_http::error::SdkHttpError;
use crate::sdk_http::messages_chat_transform_stream::Prefetched;
use crate::sdk_http::wrapper_stream::NORMALIZED_ID;

use super::execution::Run;
use super::{RunOutcome, StreamOutcome};

pub(super) async fn streamed(
    run: &Run,
    output: StreamOutput<Prefetched, UuidV4>,
) -> Result<RunOutcome, SdkHttpError> {
    let frames = drained(output).await?;
    Ok(RunOutcome {
        is_async: run.is_async,
        response: None,
        stream: Some(StreamOutcome {
            events: events(&frames)?,
            frames,
        }),
        failure: None,
    })
}

async fn drained(output: StreamOutput<Prefetched, UuidV4>) -> Result<Vec<String>, SdkHttpError> {
    let mut frames = Vec::new();
    match output {
        StreamOutput::Async(mut view) => {
            while let Some(frame) = view.next_frame().await {
                frames.push(normalized(&frame, &view.stream.state.message_id)?);
            }
        }
        StreamOutput::Sync(source) => {
            let message_id = source.driver.state.message_id.clone();
            for frame in source {
                let bytes = frame.map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
                frames.push(normalized(&bytes, &message_id)?);
            }
        }
    }
    Ok(frames)
}

// The message id is a fresh uuid4 on each side, so both replace it before comparing
fn normalized(frame: &[u8], message_id: &str) -> Result<String, SdkHttpError> {
    Ok(from_utf8(frame)
        .map_err(SdkHttpError::Utf8)?
        .replace(message_id, NORMALIZED_ID))
}

// B967 writes one "<event>: <json>" pair per frame; the case names the event and its decoded payload
fn events(frames: &[String]) -> Result<Vec<Json>, SdkHttpError> {
    let mut events = Vec::with_capacity(frames.len());
    for frame in frames {
        let mut lines = frame.lines();
        let event_line = lines.next().and_then(|line| line.strip_prefix("event: "));
        let data_line = lines.next().and_then(|line| line.strip_prefix("data: "));
        let (Some(event), Some(payload)) = (event_line, data_line) else {
            return Err(SdkHttpError::Invalid(String::from(
                "a stream frame is not an event and data pair",
            )));
        };
        let decoded = serde_json::from_str(payload).map_err(|source| {
            SdkHttpError::Invalid(format!("a stream event is not JSON: {source}"))
        })?;
        events.push(Json::Object(IndexMap::from([
            (String::from("event"), Json::Text(event.to_owned())),
            (String::from("data"), decoded),
        ])));
    }
    Ok(events)
}
