use super::super::{GenericError, Json, convert, error::internal, text_reply};
use super::pricing::Pricing;
use super::{Output, Pump, TextStream, duration, next_chunk};
use betterlite_logging::payload::response::object_field;
use betterlite_openai::text_completion_execution::http::PendingStream;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk};
use betterlite_streaming::streamed_response_assembly::{
    Request, cost::StreamLogging, records::Chunk, stream_chunk_builder,
};
use std::mem;

impl Output {
    async fn assemble(
        &self,
        rows: &[Chunk],
        now: i64,
        pricing: Option<&Pricing>,
    ) -> Result<Option<Json>, GenericError> {
        let request = Request {
            chunks: Some(rows),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging: pricing.map(|fee| -> &dyn StreamLogging { fee }),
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

fn encode(stream: &mut TextStream, chunk: StreamChunk) -> Result<String, GenericError> {
    let shaped = shaped_chunk(chunk, "").map_err(internal)?;
    let text = serde_json::to_string(&shaped).map_err(internal)?;
    stream.budget.charge(text.len()).map_err(internal)?;
    if let Some(decoded) = &mut stream.decoded {
        decoded.push(serde_json::from_str(&text).map_err(internal)?);
    }
    Ok(text)
}

async fn finalize(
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
        let pricing = stream.pricing.as_ref();
        stream.output.assemble(&history, now, pricing).await?
    };
    let usage = answer.as_ref().and_then(|body| object_field(body, "usage"));
    let result = if stream.output.complete {
        answer.as_ref().map(serde_json::to_vec)
    } else if let Some(mut chunk) = report {
        if chunk.usage.is_some() {
            chunk.usage = usage.map(convert).transpose()?;
        } else if let Some(final_usage) = usage {
            let hidden = &mut chunk.hidden_params;
            hidden.insert("usage".to_owned(), convert(final_usage)?);
        }
        Some(serde_json::to_vec(&encode(stream, chunk)?))
    } else {
        None
    };
    let payload = result.transpose().map_err(internal)?;
    stream.exhaustion_pending = payload.is_some();
    stream.terminal.set(answer);
    Ok(payload)
}

impl TextStream {
    async fn read_chunk(&mut self, pump: &mut Pump) -> Result<Option<StreamChunk>, GenericError> {
        let first = mem::take(&mut self.unread);
        duration::check(&self.errors, self.duration)?;
        match pump {
            Pump::Chat(chat) => chat.next().await,
            Pump::Text(source) => next_chunk(source)
                .await
                .transpose()
                .map_err(|error| self.errors.iteration(error, first)),
        }
    }

    pub(super) async fn relay_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(mut pump) = self.pump.take() else {
            if mem::take(&mut self.exhaustion_pending) {
                duration::check(&self.errors, self.duration)?;
            }
            return Ok(None);
        };
        let mut finish = None;
        while let Some(chunk) = self.read_chunk(&mut pump).await? {
            if self.decoded.is_none() && chunk.usage.is_some() {
                return finalize(self, pump, Some(chunk)).await;
            }
            // A serialized finish cannot be patched after a late usage frame arrives.
            if self.decoded.is_none() && chunk.hidden_params.contains_key("usage") {
                finish = Some(chunk);
                continue;
            }
            let text = encode(self, chunk)?;
            if !self.output.complete {
                self.pump = Some(pump);
                return serde_json::to_vec(&text).map(Some).map_err(internal);
            }
        }
        finalize(self, pump, finish).await
    }

    pub(super) async fn start_text(&mut self, send: PendingStream) -> Result<(), GenericError> {
        let opened = send.await.map_err(|error| self.errors.send(error))?;
        self.pump = Some(Pump::Text(Box::new(opened)));
        Ok(())
    }
}
