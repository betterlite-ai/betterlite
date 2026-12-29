use super::super::{GenericError, Json, convert, error::internal, text_reply};
use super::{Output, TextStream};
use betterlite_logging::payload::response::object_field;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::{
    error::TextCompletionError, stream::StreamState,
};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::{
    Request, records::Chunk, stream_chunk_builder,
};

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
        let reply = stream_chunk_builder(&request, &hooks).await;
        reply.map_err(internal)?.as_ref().map(convert).transpose()
    }
}

impl TextStream {
    pub(super) fn encode(&mut self, chunk: StreamChunk) -> Result<String, GenericError> {
        let shaped = shaped_chunk(chunk, "").map_err(internal)?;
        let text = serde_json::to_string(&shaped).map_err(internal)?;
        self.budget.charge(text.len()).map_err(internal)?;
        if let Some(decoded) = &mut self.decoded {
            decoded.push(serde_json::from_str(&text).map_err(internal)?);
        }
        Ok(text)
    }

    pub(super) async fn finalize(
        &mut self,
        pump: StreamState<TextCompletionError>,
        report: Option<StreamChunk>,
    ) -> Result<Option<Vec<u8>>, GenericError> {
        let answer = if let Some(mut history) = self.decoded.take() {
            let usage = pump.usage();
            Some(text_reply::from_buffer(&mut history, &self.output, usage.as_ref()).await?)
        } else {
            let (records, now) = pump.into_history();
            let history: Vec<Chunk> = convert(&records)?;
            self.output.assemble(&history, now).await?
        };
        let usage = answer.as_ref().and_then(|body| object_field(body, "usage"));
        let result = if self.output.complete {
            answer.as_ref().map(serde_json::to_vec)
        } else if let Some(mut chunk) = report {
            chunk.usage = usage.map(convert).transpose()?;
            Some(serde_json::to_vec(&self.encode(chunk)?))
        } else {
            None
        };
        let payload = result.transpose().map_err(internal)?;
        self.exhaustion_pending = payload.is_some();
        self.terminal.set(answer);
        Ok(payload)
    }
}
