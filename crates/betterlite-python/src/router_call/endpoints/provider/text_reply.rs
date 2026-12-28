use super::error::{internal, status};
use super::fields::argument;
use super::{GenericError, Json, RequestMap, convert};
use crate::moderation::text::StreamBudget;
use crate::router_call::convert::NativeErrorPayload;
use crate::router_call::endpoints::Error;
use crate::router_call::error::native;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::{records::Chunk, response::Response};
use pyo3::PyResult;

pub(in crate::router_call::endpoints) fn take_complete_response(
    args: &mut RequestMap,
) -> Result<bool, GenericError> {
    match args.shift_remove("complete_response") {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(complete)) => Ok(complete),
        Some(_) => Err(argument("complete_response", "a boolean")),
    }
}

pub(super) fn from_buffer(chunks: &[String]) -> Result<Json, GenericError> {
    let decoded = chunks
        .iter()
        .map(|chunk| serde_json::from_str(chunk).map_err(internal))
        .collect::<Result<Vec<Chunk>, _>>()?;
    convert(&assemble(&decoded)?)
}

pub(in crate::router_call::endpoints) async fn finish_chat(
    answer: AsyncAnswer,
    complete_response: bool,
) -> PyResult<AsyncAnswer> {
    let AsyncAnswer::Stream(mut stream) = answer else {
        return Ok(answer);
    };
    if !complete_response {
        return Ok(AsyncAnswer::Stream(stream));
    }
    let mut decoded = Vec::new();
    let mut budget = StreamBudget::default();
    while let Some(chunk) = stream
        .next_chunk()
        .await
        .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))?
    {
        let bytes = serde_json::to_vec(&chunk).map_err(|error| Error::Call(internal(error)))?;
        budget
            .charge(bytes.len())
            .map_err(|error| Error::Call(internal(error)))?;
        let item = serde_json::from_slice(&bytes).map_err(|error| Error::Call(internal(error)))?;
        decoded.push(item);
    }
    let response = assemble(&decoded).map_err(Error::Call)?;
    let mut fields: RequestMap = convert(&response).map_err(Error::Call)?;
    fields.insert(
        "_hidden_params".to_owned(),
        Json::Object(stream.hidden_params()),
    );
    Ok(AsyncAnswer::Response(Box::new(Json::Object(fields))))
}

fn assemble(decoded: &[Chunk]) -> Result<Response, GenericError> {
    let counter = CollectedCounter::bundled()
        .ok_or_else(|| status(Some(500), "bundled tokenizer unavailable".to_owned()))?;
    assemble_collected(decoded, &counter, chrono::Utc::now().timestamp())
        .map_err(internal)?
        .ok_or_else(|| {
            status(
                Some(500),
                "text completion stream returned no chunks".to_owned(),
            )
        })
}
