use super::super::{GenericError, Json, convert, error::internal, text_reply};
use super::{Output, TextStream, chat::Chat, duration};
use crate::router_call::streams::FINISH_USAGE;
use betterlite_core::cost::usage::tiers::resolve_billable_service_tier;
use betterlite_logging::payload::response::object_field;
use betterlite_openai::text_completion_execution::http::PendingStream;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::{
    error::TextCompletionError,
    stream::{StreamState, next_chunk},
};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk};
use betterlite_streaming::streamed_response_assembly::{
    Request, cost::StreamLogging, records::Chunk, stream_chunk_builder,
};
use std::{collections::BTreeMap, mem};

pub(super) enum Pump {
    Text(Box<StreamState<TextCompletionError>>),
    Chat(Box<Chat>),
}

impl Output {
    async fn assemble(&mut self, rows: &[Chunk], now: i64) -> Result<Option<Json>, GenericError> {
        if let Some(fee) = &mut self.pricing {
            let mut chunks = rows.iter().rev();
            let served =
                chunks.find_map(|row| row.service_tier.as_deref().filter(|tier| !tier.is_empty()));
            fee.service_tier = resolve_billable_service_tier(fee.service_tier.as_deref(), served);
        }
        let logging = self
            .pricing
            .as_ref()
            .map(|fee| -> &dyn StreamLogging { fee });
        let request = Request {
            chunks: Some(rows),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging,
            costs: &NoCosts,
            counter: &self.tokens.counter,
            metadata: None,
            now,
        };
        let hooks = silent_hooks().map_err(internal)?;
        let reply = stream_chunk_builder(&request, &hooks).await;
        reply.map_err(internal)?.as_ref().map(convert).transpose()
    }
}

pub(super) fn encode(stream: &mut TextStream, chunk: StreamChunk) -> Result<String, GenericError> {
    stream.output.late_usage |=
        stream.decoded.is_none() && chunk.hidden_params.contains_key("usage");
    let shaped = shaped_chunk(chunk, "").map_err(internal)?;
    let text = serde_json::to_string(&shaped).map_err(internal)?;
    stream.budget.charge(text.len()).map_err(internal)?;
    if let Some(decoded) = &mut stream.decoded {
        decoded.push(serde_json::from_str(&text).map_err(internal)?);
    }
    Ok(text)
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
        let (records, now) = match pump {
            Pump::Chat(chat) => chat.history(),
            Pump::Text(source) => source.into_history(),
        };
        let mut history: Vec<Chunk> = convert(&records)?;
        // The builder reads _hidden_params while the transport serializes hidden_params.
        for (row, record) in history.iter_mut().zip(records) {
            row.hidden_params = Some(JsonValue::Object(record.hidden_params));
        }
        stream.output.assemble(&history, now).await?
    };
    let field = |key| answer.as_ref().and_then(|body| object_field(body, key));
    let usage = field("usage");
    let result = if stream.output.complete {
        answer.as_ref().map(serde_json::to_vec)
    } else if let Some(mut chunk) = report {
        chunk.usage = usage.map(convert).transpose()?;
        let tier = "service_tier";
        if let Some(value @ Json::Text(_)) = field(tier) {
            chunk.extra.insert(tier.to_owned(), convert(value)?);
        }
        Some(serde_json::to_vec(&encode(stream, chunk)?))
    } else if stream.output.late_usage {
        usage.map(|value| serde_json::to_vec(&BTreeMap::from([(FINISH_USAGE, value)])))
    } else {
        None
    };
    let payload = result.transpose().map_err(internal)?;
    stream.exhaustion_pending = payload.is_some();
    stream.terminal.set(answer);
    Ok(payload)
}

impl TextStream {
    pub(super) async fn read_chunk(
        &mut self,
        pump: &mut Pump,
    ) -> Result<Option<StreamChunk>, GenericError> {
        let first = !mem::replace(&mut self.opened, true);
        duration::check(&self.errors, self.duration)?;
        match pump {
            Pump::Chat(chat) => chat.next(&self.errors, first).await,
            Pump::Text(source) => next_chunk(source)
                .await
                .transpose()
                .map_err(|error| self.errors.iteration(error, first)),
        }
    }

    pub(super) async fn start_text(&mut self, send: PendingStream) -> Result<(), GenericError> {
        let opened = send.await.map_err(|error| self.errors.send(error))?;
        self.pump = Some(Pump::Text(Box::new(opened)));
        Ok(())
    }
}
