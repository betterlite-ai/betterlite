use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_a2a::version_convert::JsonObject;
use betterlite_core::api::messages_chat_output::{
    error::ChatOutputError, response::response_message,
};
use betterlite_core::api::messages_fake_stream::{MessagesFakeStream, MessagesFakeStreamError};
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_http::proxy::{
    outbound::{OutboundRequest, RequestBody},
    transport_error::TransportError,
};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::{arguments::json::Object as Options, message_content::Message};
use betterlite_provider::a2a_chat::{
    error::{A2aError, A2aFailure},
    reply::{ReplyInput, TokenCounter, transform_response},
    request::{transform_request, validate_environment},
};
use betterlite_provider::ollama_chat::ids::RandomIds;
use betterlite_tokenizer::count::error::CountError;
use http::Method;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::value::RawValue;
use url::Url;

use super::AgentRoute;
use crate::app::inference::sdk_hooks::direct::streamed;
use crate::messages_call::outcome::MessagesOutcome;

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentError {
    #[error("the agent configuration or reply is invalid")]
    Fields(#[from] ResponseRewriteError),
    #[error("invalid agent URL")]
    Base(#[from] url::ParseError),
    #[error("invalid agent headers")]
    Headers(#[from] http::Error),
    #[error(transparent)]
    Request(#[from] A2aFailure),
    #[error("invalid agent JSON")]
    Json(#[from] serde_json::Error),
    #[error("the A2A transport failed")]
    Transport(#[from] TransportError),
    #[error("the agent returned HTTP {0}")]
    Refused(u16),
    #[error("the A2A agent returned an invalid reply")]
    Reply(#[from] A2aError),
    #[error(transparent)]
    Output(#[from] ChatOutputError),
    #[error(transparent)]
    Stream(#[from] MessagesFakeStreamError),
}

impl AgentError {
    pub(super) const fn status(&self) -> u16 {
        if let Self::Refused(status) = self {
            return *status;
        }
        502
    }
}

#[derive(Deserialize)]
struct Request {
    model: String,
    api_base: String,
    messages: Vec<Message>,
    stream: Option<bool>,
}
#[derive(Deserialize)]
struct Settings {
    api_key: Option<SecretString>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[async_trait]
impl TokenCounter for AgentRoute {
    async fn count_messages(&self, model: &str, messages: &[Message]) -> Result<u64, CountError> {
        let counter = self.counter.as_ref().ok_or(CountError::MissingInput)?;
        let rows: Vec<_> = serde_json::to_vec(messages)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|source| CountError::Json { source })?;
        let count = counter
            .count_tokens(model, None, Some(&rows), false)
            .await?;
        u64::try_from(count).map_err(|_| CountError::Overflow)
    }

    async fn count_response_tokens(&self, model: &str, text: &str) -> Result<u64, CountError> {
        let counter = self.counter.as_ref().ok_or(CountError::MissingInput)?;
        let count = counter.count_tokens(model, Some(text), None, true).await?;
        u64::try_from(count).map_err(|_| CountError::Overflow)
    }
}

pub(super) async fn complete(
    route: &AgentRoute,
    params: Option<&BTreeMap<String, Box<RawValue>>>,
    data: JsonObject,
) -> Result<MessagesOutcome, AgentError> {
    let request: Request = transcode(&data)?;
    let settings: Settings = transcode(&params)?;
    let headers = validate_environment(&settings.headers, settings.api_key.as_ref());
    let body = transform_request(&request.messages, &Options::new(), &RandomIds)?;
    let client = &route.client;
    let upstream = client
        .send_buffered(OutboundRequest {
            method: Method::POST,
            url: Url::parse(&request.api_base)?,
            query: Vec::new(),
            headers: header_map(&headers)?,
            body: RequestBody::Json(serde_json::to_vec(&body)?),
            deadline: client.limits.read_timeout,
        })
        .await?;
    if !(200..300).contains(&upstream.status) {
        return Err(AgentError::Refused(upstream.status));
    }
    let input = ReplyInput {
        status: upstream.status,
        headers: &BTreeMap::new(),
        body: &upstream.body,
        messages: &request.messages,
        model: &request.model,
    };
    let reply = transform_response(&input, &RandomIds, route).await?;
    let answer = response_message(&transcode(&reply)?, None, None)?;
    let hidden = Object::new();
    if request.stream.unwrap_or(false) {
        let events = MessagesFakeStream::new(&transcode(&answer)?)?;
        return Ok(streamed(events, hidden));
    }
    Ok(MessagesOutcome::Message {
        body: transcode(&answer)?,
        hidden,
    })
}
