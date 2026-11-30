use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::extras::convert_generic_chunk;
use betterlite_streaming::stream_chunk_shaping::records::GenericChunk;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{
    ChatResponse as StreamedChatResponse, Response,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use crate::chat::response::ChatResponse;
use crate::embedding::EmbeddingResponse;
use crate::error::ProviderError;
use crate::gigachat_chat::config::GigachatBearer;
use crate::gigachat_chat::error::GigaChatError;
use crate::gigachat_chat::reply::{ReplyInput, transform_response as chat_reply};
use crate::gigachat_embedding::transform_response as embedding_reply;
use crate::gigachat_stream::{StreamEvent, chunk_parser};
use crate::gigachat_utils::{UuidIds, get_api_base};
use crate::openai_base_config::{Headers, Object};
use crate::passthrough::transformation::BasePassthroughConfig;
use crate::passthrough::transformation::types::{
    PassthroughError, PassthroughLogging, PassthroughTarget, PassthroughUrlRequest, RelayedResponse,
};

mod tests;

const ACCEPT: &str = "Accept";
const AUTHORIZATION: &str = "Authorization";
const CONTENT_TYPE: &str = "Content-Type";
const DATA_PREFIX: &str = "data: ";
const DONE: &str = "[DONE]";
const JSON_CONTENT: &str = "application/json";
const STREAM: &str = "stream";
// the pass-through logging parse has no clock, and only the body's own created value is a fact
const NO_CREATED: u64 = 0;

#[derive(Debug, Error)]
pub enum GigachatPassthroughError {
    #[error(transparent)]
    Passthrough(#[from] PassthroughError),
    #[error("{}", .0.message)]
    Provider(Box<ProviderError>),
    #[error("the GigaChat token could not be fetched: {0}")]
    Token(#[source] Box<GigaChatError>),
}

impl From<ProviderError> for GigachatPassthroughError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(Box::new(error))
    }
}

#[derive(Debug)]
pub enum GigachatPassthroughLogged {
    Chat(Box<ChatResponse>),
    Embedding(Box<EmbeddingResponse>),
    Streamed(Box<StreamedChatResponse>),
}

// the caller resolves GIGACHAT_API_BASE and GIGACHAT_API_KEY, and an empty value counts as unset
#[derive(Debug, Clone, Default)]
pub struct GigachatPassthroughConfig {
    pub api_base_env: Option<String>,
    pub api_key_env: Option<SecretString>,
    // LiteLLM runs stream_chunk_builder over the translated chunks; the caller hands the counter in once.
    pub counter: Option<CollectedCounter>,
}

impl GigachatPassthroughConfig {
    #[must_use]
    pub fn get_api_key<'key>(
        &'key self,
        api_key: Option<&'key SecretString>,
    ) -> Option<&'key SecretString> {
        api_key
            .filter(|key| !key.expose_secret().is_empty())
            .or_else(|| {
                self.api_key_env
                    .as_ref()
                    .filter(|key| !key.expose_secret().is_empty())
            })
    }
}

pub async fn validate_environment(
    headers: Headers,
    credentials: Option<&SecretString>,
    bearer: &dyn GigachatBearer,
) -> Result<Headers, GigachatPassthroughError> {
    let supplied = credentials.filter(|value| !value.expose_secret().is_empty());
    let token = bearer
        .access_token(supplied)
        .await
        .map_err(|error| GigachatPassthroughError::Token(Box::new(error)))?;
    let mut merged = headers;
    merged.insert(
        String::from(AUTHORIZATION),
        format!("Bearer {}", token.expose_secret()),
    );
    merged.insert(String::from(CONTENT_TYPE), String::from(JSON_CONTENT));
    merged.insert(String::from(ACCEPT), String::from(JSON_CONTENT));
    Ok(merged)
}

// LiteLLM's get_base_model returns its argument and get_models defers to the model-info owner, so neither has an override here.
impl BasePassthroughConfig for GigachatPassthroughConfig {
    type Error = GigachatPassthroughError;
    type Logged = GigachatPassthroughLogged;

    fn is_streaming_request(&self, _endpoint: &str, request_data: &Object) -> bool {
        matches!(request_data.get(STREAM), Some(Value::Bool(true)))
    }

    fn get_complete_url(
        &self,
        request: &PassthroughUrlRequest<'_>,
    ) -> Result<(Url, String), Self::Error> {
        let base = get_api_base(request.api_base, self.api_base_env.as_deref());
        let complete = format!("{base}/{}", request.target.endpoint.trim_start_matches('/'));
        let url = Url::parse(&complete).map_err(|source| PassthroughError::InvalidUrl {
            url: complete.clone(),
            source,
        })?;
        Ok((url, base))
    }

    fn logging_non_streaming_response(
        &self,
        target: &PassthroughTarget<'_>,
        response: &RelayedResponse<'_>,
        _request_data: &Object,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Self::Logged> {
        if target.endpoint.contains("completions") {
            let input = ReplyInput {
                status_code: response.status_code,
                body: response.body,
                model: target.model,
                created: NO_CREATED,
                structured_output: false,
            };
            return chat_reply(&UuidIds, &input)
                .ok()
                .map(|reply| GigachatPassthroughLogged::Chat(Box::new(reply)));
        }
        if target.endpoint.contains("embeddings") {
            return embedding_reply(response.body)
                .ok()
                .map(|reply| GigachatPassthroughLogged::Embedding(Box::new(reply)));
        }
        None
    }

    fn handle_collected_chunks(
        &self,
        all_chunks: &[String],
        _logging_obj: &mut dyn PassthroughLogging,
        _target: &PassthroughTarget<'_>,
    ) -> Option<Self::Logged> {
        let parsed = parsed_chunks(all_chunks);
        if parsed.is_empty() {
            return None;
        }
        let Some(counter) = self.counter.as_ref() else {
            tracing::warn!(
                "Unable to build complete streaming response for GigaChat passthrough endpoint: the bundled cl100k tokenizer is missing"
            );
            return None;
        };
        let chunks = builder_chunks(&parsed)?;
        match assemble_collected(&chunks, counter, system_instant().seconds) {
            Ok(Some(Response::Chat(response))) => {
                Some(GigachatPassthroughLogged::Streamed(response))
            }
            Ok(Some(Response::Text(_))) => {
                tracing::warn!(
                    "Unable to build complete streaming response for GigaChat passthrough endpoint: the chunks build a text completion"
                );
                None
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    "Unable to build complete streaming response for GigaChat passthrough endpoint: {error}"
                );
                None
            }
        }
    }
}

// LiteLLM converts every translated chunk to a ModelResponseStream, which serializes to the builder's OpenAI chunk shape.
fn builder_chunks(parsed: &[GenericChunk]) -> Option<Vec<Chunk>> {
    let mut chunks = Vec::with_capacity(parsed.len());
    for chunk in parsed {
        let converted = convert_generic_chunk(chunk, system_instant, Uuid::new_v4);
        let collected: Result<Chunk, serde_json::Error> =
            serde_json::to_value(&converted).and_then(serde_json::from_value);
        match collected {
            Ok(projected) => chunks.push(projected),
            Err(error) => {
                tracing::warn!(
                    "Unable to build complete streaming response for GigaChat passthrough endpoint: a chunk could not be projected: {error}"
                );
                return None;
            }
        }
    }
    Some(chunks)
}

// LiteLLM trims the line, strips the SSE prefix, decodes the object and keeps the chunks its parser answers a model response for.
fn parsed_chunks(all_chunks: &[String]) -> Vec<GenericChunk> {
    let mut chunks = Vec::new();
    for chunk in all_chunks {
        let line = chunk.trim();
        if line == DONE {
            continue;
        }
        let payload = line.strip_prefix(DATA_PREFIX).unwrap_or(line);
        let Ok(Value::Object(_)) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if let Ok(StreamEvent::Chunk(parsed)) = chunk_parser(payload.as_bytes(), &UuidIds) {
            chunks.push(*parsed);
        }
    }
    chunks
}
