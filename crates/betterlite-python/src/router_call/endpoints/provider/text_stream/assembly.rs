use super::super::{GenericError, Json, convert, error::internal, text_reply};
use super::{
    Answer, GenericOutcome, Output, Relay, TextSession, TextStream, chat::Chat, duration,
    http::PendingStream, loads_stream_duration_settings,
};
use betterlite_logging::payload::response::object_field;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::stream::next_chunk;
use betterlite_openai::text_completion_transport::{
    error::TextCompletionError, stream::StreamState,
};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk};
use betterlite_streaming::streamed_response_assembly::{
    Request, cost::response_cost_value, records::Chunk, response::Response, stream_chunk_builder,
};
use rust_decimal::Decimal;
use std::{collections::BTreeMap, mem};

pub(super) enum Pump {
    Text(Box<StreamState<TextCompletionError>>),
    Chat(Box<Chat>),
}

impl Output {
    async fn assemble(&self, rows: &[Chunk], now: i64) -> Result<Option<Json>, GenericError> {
        let request = Request {
            chunks: Some(rows),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging: None,
            costs: &NoCosts,
            counter: &self.tokens.counter,
            metadata: None,
            now,
        };
        let hooks = silent_hooks().map_err(internal)?;
        let mut reply = stream_chunk_builder(&request, &hooks)
            .await
            .map_err(internal)?;
        if let (Some(route), Some(Response::Chat(answer))) = (&self.route, &mut reply)
            && answer.usage.cost.is_none()
            && let Ok(cost) = route.cost(&self.costs, answer).await.inspect_err(|error| {
                tracing::debug!(%error, "Could not price streamed text usage");
            })
            && cost > Decimal::ZERO
        {
            answer.usage.cost = Some(cost);
            if let Some(value) = response_cost_value(cost) {
                answer
                    .hidden_params
                    .insert("response_cost".to_owned(), value);
            }
        }
        reply.as_ref().map(convert).transpose()
    }
}

pub(super) fn encode(stream: &mut TextStream, chunk: StreamChunk) -> Result<String, GenericError> {
    stream.output.late_usage |=
        stream.output.route.is_some() && chunk.hidden_params.contains_key("usage");
    let shaped = shaped_chunk(chunk, "").map_err(internal)?;
    let text = serde_json::to_string(&shaped).map_err(internal)?;
    stream.budget.charge(text.len()).map_err(internal)?;
    if let Some(decoded) = &mut stream.decoded {
        decoded.push(serde_json::from_str(&text).map_err(internal)?);
    }
    Ok(text)
}

fn provider_history(pump: Pump) -> Result<(Vec<Chunk>, i64), GenericError> {
    let (records, now) = match pump {
        Pump::Chat(chat) => chat.history(),
        Pump::Text(source) => source.into_history(),
    };
    let mut rows: Vec<Chunk> = convert(&records)?;
    // The builder reads _hidden_params while the transport serializes hidden_params.
    for (row, record) in rows.iter_mut().zip(records) {
        row.hidden_params = Some(JsonValue::Object(record.hidden_params));
    }
    Ok((rows, now))
}

pub(super) async fn finalize(
    stream: &mut TextStream,
    pump: Pump,
    report: Option<StreamChunk>,
) -> Result<Option<Vec<u8>>, GenericError> {
    let answer = if let Some(mut history) = stream.decoded.take() {
        let usage = match pump {
            Pump::Text(source) => source.usage(),
            Pump::Chat(_) => None,
        };
        Some(text_reply::from_buffer(&mut history, &stream.output, usage.as_ref()).await?)
    } else {
        let (history, now) = provider_history(pump)?;
        stream.output.assemble(&history, now).await?
    };
    let usage = answer.as_ref().and_then(|body| object_field(body, "usage"));
    let result = if stream.output.complete {
        answer.as_ref().map(serde_json::to_vec)
    } else if let Some(mut chunk) = report {
        chunk.usage = usage.map(convert).transpose()?;
        let tier = "service_tier";
        let served = answer.as_ref().and_then(|body| object_field(body, tier));
        if let Some(value @ Json::Text(_)) = served {
            chunk.extra.insert(tier.to_owned(), convert(value)?);
        }
        Some(serde_json::to_vec(&encode(stream, chunk)?))
    } else if stream.output.late_usage {
        stream.duration = None;
        let key = "_router_text_finish_usage";
        usage.map(|value| serde_json::to_vec(&BTreeMap::from([(key, value)])))
    } else {
        None
    };
    let payload = result.transpose().map_err(internal)?;
    stream.exhaustion_pending = payload.is_some();
    stream.terminal.set(answer);
    Ok(payload)
}

pub(super) async fn read_chunk(
    stream: &mut TextStream,
    pump: &mut Pump,
) -> Result<Option<StreamChunk>, GenericError> {
    let first = !mem::replace(&mut stream.opened, true);
    duration::check(&stream.errors, stream.duration)?;
    match pump {
        Pump::Chat(chat) => chat.next(&stream.errors, first).await,
        Pump::Text(source) => next_chunk(source)
            .await
            .transpose()
            .map_err(|error| stream.errors.iteration(error, first)),
    }
}
pub(super) async fn start(
    session: &TextSession,
    mut stream: Box<TextStream>,
    send: PendingStream,
) -> Answer {
    if stream.decoded.is_none() {
        let settings = loads_stream_duration_settings(&session.environment).map_err(internal)?;
        stream.pending = Some((send, settings.max_streaming_duration_seconds));
        return Ok(GenericOutcome::Stream(stream));
    }
    open(&mut stream, send).await?;
    Ok(GenericOutcome::Stream(Box::new(Relay::Text(stream))))
}
pub(super) async fn open(stream: &mut TextStream, send: PendingStream) -> Result<(), GenericError> {
    let state = send.await.map_err(|error| stream.errors.send(error))?;
    stream.pump = Some(Pump::Text(Box::new(state)));
    Ok(())
}
