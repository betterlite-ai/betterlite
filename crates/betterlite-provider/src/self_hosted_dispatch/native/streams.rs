use std::collections::VecDeque;

use betterlite_http::error::HttpError;
use betterlite_openai::aleph_alpha::error::AlephAlphaError;
use betterlite_openai::aleph_alpha::lines::LineDecoder;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::{
    GenericChunk, JsonObject, JsonValue, StreamChoice, StreamChunk, StreamDelta, Usage,
};
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use serde::Serialize;
use serde_json::Number;

use crate::ollama_chat::error::OllamaError;
use crate::ollama_chat::ids::RandomIds;
use crate::ollama_chat::stream::chunk::{
    DeltaToolCall, OllamaStreamChunk, StreamDelta as ChatDelta,
};
use crate::ollama_chat::stream::{OllamaChatIterator, OllamaStreamStep};
use crate::ollama_chat::usage::Usage as ChatUsage;
use crate::ollama_generate::stream::{
    GenerateStreamChunk, GenerateStreamStep, OllamaGenerateIterator,
};
use crate::self_hosted_dispatch::SelfHosted;
use crate::triton::error::TritonError;
use crate::triton::stream::decode_stream_line;

// LiteLLM's line readers stop a line at 1 MiB, and the Ollama chunks are whole NDJSON lines.
const LINE_LIMIT: usize = 0x0010_0000;
const DATA_PREFIX: &str = "data:";
const DONE_MARKER: &str = "[DONE]";

// httpx's aiter_lines feeds LiteLLM one line at a time, so the body is split before each item is decoded.
pub(super) fn chunks(
    member: SelfHosted,
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
) -> BoxStream<'static, Result<ProviderChunk, StreamError>> {
    let reader = match member {
        SelfHosted::Ollama => Reader::Ollama(OllamaGenerateIterator::default()),
        SelfHosted::OllamaChat => Reader::OllamaChat(OllamaChatIterator::default()),
        SelfHosted::Triton => Reader::Triton,
        SelfHosted::Oobabooga => Reader::Oobabooga,
        SelfHosted::HostedVllm
        | SelfHosted::Vllm
        | SelfHosted::Lemonade
        | SelfHosted::DockerModelRunner
        | SelfHosted::Llamafile
        | SelfHosted::LmStudio
        | SelfHosted::Xinference
        | SelfHosted::Petals => Reader::Empty,
    };
    stream::unfold(
        Source {
            upstream,
            reader,
            decoder: LineDecoder::new(LINE_LIMIT),
            pending: VecDeque::new(),
            failure: None,
            ended: false,
        },
        |mut state| async move {
            let item = next_chunk(&mut state).await;
            item.map(|chunk| (chunk, state))
        },
    )
    .boxed()
}

// The Oobabooga lines are read as OpenAI frames, where LiteLLM's wrapper reads them as generic strings.
pub(super) fn oobabooga_chunks(
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
) -> BoxStream<'static, Result<ProviderChunk, StreamError>> {
    chunks(SelfHosted::Oobabooga, upstream)
}

struct Source {
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    reader: Reader,
    decoder: LineDecoder,
    pending: VecDeque<String>,
    failure: Option<StreamError>,
    ended: bool,
}

enum Reader {
    Ollama(OllamaGenerateIterator),
    OllamaChat(OllamaChatIterator),
    Triton,
    Oobabooga,
    Empty,
}

enum Step {
    Chunk(ProviderChunk),
    Skip,
    End,
}

async fn next_chunk(source: &mut Source) -> Option<Result<ProviderChunk, StreamError>> {
    loop {
        let line = match next_line(source).await? {
            Ok(line) => line,
            Err(error) => return Some(Err(error)),
        };
        match decoded(&mut source.reader, &line) {
            Ok(Step::Chunk(chunk)) => return Some(Ok(chunk)),
            Ok(Step::Skip) => {}
            Ok(Step::End) => return None,
            Err(error) => return Some(Err(error)),
        }
    }
}

fn decoded(reader: &mut Reader, line: &str) -> Result<Step, StreamError> {
    match reader {
        Reader::Ollama(iterator) => generate_step(iterator, line),
        Reader::OllamaChat(iterator) => ollama_chat_step(iterator, line),
        Reader::Triton => triton_step(line),
        Reader::Oobabooga => oobabooga_step(line),
        Reader::Empty => Ok(Step::End),
    }
}

fn generate_step(iterator: &mut OllamaGenerateIterator, line: &str) -> Result<Step, StreamError> {
    if line.trim().is_empty() {
        return Ok(Step::Skip);
    }
    let ids = RandomIds;
    match iterator.chunk_parser(line.as_bytes(), system_clock(), &ids) {
        Ok(GenerateStreamStep::Done(done)) => Ok(Step::Chunk(ProviderChunk::Generic(Box::new(
            GenericChunk {
                text: done.text,
                tool_use: None,
                is_finished: done.is_finished,
                finish_reason: done.finish_reason,
                usage: done.usage.map(usage),
                index: None,
                provider_specific_fields: None,
            },
        )))),
        Ok(GenerateStreamStep::Chunk(chunk)) => Ok(Step::Chunk(ProviderChunk::Json(Box::new(
            chunk_json(chunk)?,
        )))),
        Err(source) => Err(StreamError::Chunk {
            source: ChunkSource::Ollama(source),
        }),
    }
}

fn ollama_chat_step(iterator: &mut OllamaChatIterator, line: &str) -> Result<Step, StreamError> {
    let ids = RandomIds;
    match iterator.next_chunk(line, system_clock(), &ids) {
        Ok(OllamaStreamStep::Chunk(chunk)) => Ok(Step::Chunk(ProviderChunk::Json(Box::new(
            chat_json(*chunk)?,
        )))),
        Ok(OllamaStreamStep::Skipped) => Ok(Step::Skip),
        Ok(OllamaStreamStep::Done) => Ok(Step::End),
        Err(source) => Err(StreamError::Chunk {
            source: ChunkSource::Ollama(source),
        }),
    }
}

fn triton_step(line: &str) -> Result<Step, StreamError> {
    if line.trim().is_empty() {
        return Ok(Step::Skip);
    }
    let chunk = decode_stream_line(line).map_err(|source| StreamError::Chunk {
        source: ChunkSource::Triton(source),
    })?;
    Ok(Step::Chunk(ProviderChunk::Generic(Box::new(
        GenericChunk {
            text: chunk.text,
            tool_use: None,
            is_finished: chunk.is_finished,
            finish_reason: chunk.finish_reason,
            usage: None,
            index: Some(chunk.index),
            provider_specific_fields: None,
        },
    ))))
}

fn oobabooga_step(line: &str) -> Result<Step, StreamError> {
    let payload = line.strip_prefix(DATA_PREFIX).unwrap_or(line).trim();
    if payload.is_empty() {
        return Ok(Step::Skip);
    }
    if payload == DONE_MARKER {
        return Ok(Step::End);
    }
    let value: JsonValue = serde_json::from_str(payload)?;
    if matches!(value, JsonValue::Object(_)) {
        return Ok(Step::Chunk(ProviderChunk::Json(Box::new(value))));
    }
    Ok(Step::Skip)
}

fn chunk_json(chunk: GenerateStreamChunk) -> Result<JsonValue, StreamError> {
    let choices = chunk
        .choices
        .into_iter()
        .map(|choice| StreamChoice {
            index: i64::from(choice.index),
            delta: delta(choice.delta),
            finish_reason: choice.finish_reason,
            logprobs: None,
            extra: JsonObject::new(),
        })
        .collect();
    to_json(&StreamChunk {
        id: chunk.id,
        object: chunk.object,
        created: chunk.created,
        model: chunk.model.unwrap_or_default(),
        system_fingerprint: None,
        choices,
        usage: chunk.usage.map(usage),
        provider_specific_fields: None,
        hidden_params: JsonObject::new(),
        extra: JsonObject::new(),
    })
}

fn chat_json(chunk: OllamaStreamChunk) -> Result<JsonValue, StreamError> {
    let choices = chunk
        .choices
        .into_iter()
        .map(|choice| StreamChoice {
            index: i64::from(choice.index),
            delta: delta(choice.delta),
            finish_reason: choice.finish_reason,
            logprobs: None,
            extra: JsonObject::new(),
        })
        .collect();
    to_json(&StreamChunk {
        id: chunk.id,
        object: chunk.object,
        created: chunk.created,
        model: chunk.model,
        system_fingerprint: None,
        choices,
        usage: chunk.usage.map(usage),
        provider_specific_fields: None,
        hidden_params: JsonObject::new(),
        extra: JsonObject::new(),
    })
}

fn delta(value: ChatDelta) -> StreamDelta {
    StreamDelta {
        content: value.content,
        role: None,
        function_call: None,
        tool_calls: value.tool_calls.map(tool_calls),
        audio: None,
        images: None,
        annotations: None,
        reasoning_content: value.reasoning_content,
        thinking_blocks: None,
        provider_specific_fields: None,
        extra: JsonObject::new(),
    }
}

// The OpenAI delta tool-call shape LiteLLM's chunk serializes.
fn tool_calls(calls: Vec<DeltaToolCall>) -> JsonValue {
    JsonValue::Array(
        calls
            .into_iter()
            .map(|call| {
                let mut fields = JsonObject::new();
                if let Some(id) = call.id {
                    fields.insert(String::from("id"), JsonValue::String(id));
                }
                fields.insert(String::from("type"), JsonValue::String(call.kind));
                fields.insert(
                    String::from("index"),
                    JsonValue::Number(Number::from(call.index)),
                );
                let mut function = JsonObject::new();
                if let Some(name) = call.function.name {
                    function.insert(String::from("name"), JsonValue::String(name));
                }
                function.insert(
                    String::from("arguments"),
                    JsonValue::String(call.function.arguments),
                );
                fields.insert(String::from("function"), JsonValue::Object(function));
                JsonValue::Object(fields)
            })
            .collect(),
    )
}

fn usage(value: ChatUsage) -> Usage {
    Usage {
        prompt_tokens: i64::try_from(value.prompt_tokens).unwrap_or(i64::MAX),
        completion_tokens: i64::try_from(value.completion_tokens).unwrap_or(i64::MAX),
        total_tokens: i64::try_from(value.total_tokens).unwrap_or(i64::MAX),
        cost: None,
        prompt_tokens_details: None,
        completion_tokens_details: None,
        extra: JsonObject::new(),
    }
}

fn to_json<T>(value: &T) -> Result<JsonValue, StreamError>
where
    T: Serialize,
{
    let wire = serde_json::to_string(value)?;
    Ok(serde_json::from_str(&wire)?)
}

impl Source {
    // reads until a line is ready: each read adds the lines it completed, and the end of the body flushes the last.
    async fn fill(&mut self) -> Result<(), StreamError> {
        while self.pending.is_empty() && !self.ended {
            let pushed = match self.upstream.next().await {
                Some(Ok(bytes)) => Some(self.decoder.push(&bytes, &mut self.pending)),
                Some(Err(source)) => {
                    self.ended = true;
                    self.failure = Some(StreamError::Upstream { source });
                    None
                }
                None => {
                    self.decoder.flush(&mut self.pending);
                    self.ended = true;
                    None
                }
            };
            if let Some(Err(source)) = pushed {
                self.ended = true;
                self.failure = Some(StreamError::Line { source });
            }
        }
        if !self.pending.is_empty() {
            return Ok(());
        }
        self.failure.take().map_or(Ok(()), Err)
    }
}

async fn next_line(source: &mut Source) -> Option<Result<String, StreamError>> {
    if let Err(error) = source.fill().await {
        return Some(Err(error));
    }
    source.pending.pop_front().map(Ok)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StreamError {
    #[error("the upstream stream could not be read: {source}")]
    Upstream {
        #[source]
        source: HttpError,
    },
    #[error("a stream line could not be read: {source}")]
    Line {
        #[source]
        source: AlephAlphaError,
    },
    #[error("a stream chunk was invalid: {source}")]
    Chunk {
        #[source]
        source: ChunkSource,
    },
    #[error("a stream chunk did not fit the frame shape: {source}")]
    Conversion {
        #[from]
        source: serde_json::Error,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChunkSource {
    #[error(transparent)]
    Ollama(#[from] OllamaError),
    #[error(transparent)]
    Triton(#[from] TritonError),
}
