use super::error::{internal, status};
use super::fields::argument;
use super::{GenericError, Json, RequestMap, convert};
use crate::moderation::text::{StreamBudget, TextAnswer};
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
use betterlite_tokenizer::count::{Counter, request::Message};
use pyo3::PyResult;
use serde_json::Number;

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
    chunks: Vec<String>,
    prompt: Option<Vec<Json>>,
    counter: &Counter,
    complete: bool,
    reported: Option<TextUsage>,
) -> Result<Json, GenericError> {
    if !complete && let Some(usage) = &reported {
        return buffered(chunks, Some(usage.total_tokens));
    }
    let mut decoded = chunks
        .iter()
        .map(|chunk| serde_json::from_str(chunk).map_err(internal))
        .collect::<Result<Vec<Chunk>, _>>()?;
    // collect_stream attaches the wrapper's synthetic zero to the last chunk even when no usage was reported.
    if let Some(last) = decoded.last_mut() {
        last.usage = reported.as_ref().map(convert).transpose()?;
    }
    let messages: Option<Vec<Message>> = convert(&prompt)?;
    let request = Request {
        chunks: Some(&decoded),
        messages: messages.as_deref(),
        count_prompt_tokens: None,
        logging: None,
        costs: &NoCosts,
        counter,
        metadata: None,
        now: chrono::Utc::now().timestamp(),
    };
    let hooks = silent_hooks().map_err(internal)?;
    let assembled = stream_chunk_builder(&request, &hooks).await;
    if complete {
        let response = assembled.map_err(internal)?.ok_or_else(|| {
            status(
                Some(500),
                "text completion stream returned no chunks".to_owned(),
            )
        })?;
        return convert(&response);
    }
    let total = assembled.ok().flatten().map(|response| match response {
        Response::Chat(chat) => chat.usage.total_tokens,
        Response::Text(text) => text.usage.total_tokens,
    });
    buffered(chunks, total)
}

fn buffered(chunks: Vec<String>, total: Option<i64>) -> Result<Json, GenericError> {
    let mut fields: RequestMap = convert(&TextAnswer::Chunks { chunks })?;
    if let Some(tokens) = total {
        fields.insert(
            "router_text_usage".to_owned(),
            Json::Number(Number::from(tokens)),
        );
    }
    Ok(Json::Object(fields))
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
