use super::error::{internal, status};
use super::fields::argument;
use super::text_stream::Output;
use super::{GenericError, Json, RequestMap, convert};
use crate::moderation::text::StreamBudget;
use crate::router_call::convert::NativeErrorPayload;
use crate::router_call::endpoints::Error;
use crate::router_call::error::native;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::{
    Request,
    records::Chunk,
    response::{Response, TextUsage},
    stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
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

pub(super) async fn from_buffer(
    decoded: &mut [Chunk],
    output: &Output,
    reported: Option<&TextUsage>,
) -> Result<Json, GenericError> {
    if let (false, Some(usage)) = (output.complete, reported) {
        let fields = RequestMap::from([("usage".to_owned(), convert(usage)?)]);
        return Ok(Json::Object(fields));
    }
    // A closing chunk may carry a synthetic zero even when the SDK got no report.
    if let Some(last) = decoded.last_mut() {
        last.usage = reported.map(convert).transpose()?;
    }
    let messages: Option<Vec<Message>> = convert(&output.prompt)?;
    let request = Request {
        chunks: Some(decoded),
        messages: messages.as_deref(),
        count_prompt_tokens: None,
        logging: None,
        costs: &NoCosts,
        counter: &output.tokens.counter,
        metadata: None,
        now: chrono::Utc::now().timestamp(),
    };
    let hooks = silent_hooks().map_err(internal)?;
    let assembled = stream_chunk_builder(&request, &hooks).await;
    let empty = || {
        status(
            Some(500),
            "text completion stream returned no chunks".to_owned(),
        )
    };
    let response = assembled.map_err(internal)?.ok_or_else(empty)?;
    convert(&response)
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
