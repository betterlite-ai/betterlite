use super::error::{internal, status};
use super::fields::argument;
use super::{GenericError, Json, RequestMap, convert};
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::records::Chunk;

pub(super) fn take_complete_response(args: &mut RequestMap) -> Result<bool, GenericError> {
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
    let counter = CollectedCounter::bundled()
        .ok_or_else(|| status(Some(500), "bundled tokenizer unavailable".to_owned()))?;
    let response = assemble_collected(&decoded, &counter, chrono::Utc::now().timestamp())
        .map_err(internal)?
        .ok_or_else(|| {
            status(
                Some(500),
                "text completion stream returned no chunks".to_owned(),
            )
        })?;
    convert(&response)
}
