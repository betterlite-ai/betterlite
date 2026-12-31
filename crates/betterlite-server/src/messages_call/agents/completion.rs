use std::collections::BTreeMap;

use betterlite_a2a::a2a_text::{A2aResponse, A2aTextError, extract_text_from_a2a_response};
use betterlite_a2a::version_convert::JsonObject;
use betterlite_core::api::messages_chat_output::{
    error::ChatOutputError,
    records::{ChoiceRecord, MessageRecord, ResponseRecord},
    response::response_message,
};
use betterlite_core::api::messages_fake_stream::{MessagesFakeStream, MessagesFakeStreamError};
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_http::proxy::{
    ProxiedClient,
    outbound::{OutboundRequest, RequestBody},
    transport_error::TransportError,
};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::{arguments::json::Object as Options, message_content::Message};
use betterlite_provider::a2a_chat::{
    MAX_TEXT_DEPTH,
    error::A2aFailure,
    request::{transform_request, validate_environment},
};
use betterlite_provider::ollama_chat::ids::RandomIds;
use http::Method;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::value::RawValue;
use url::Url;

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
    #[error(transparent)]
    Text(#[from] A2aTextError),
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

#[derive(Deserialize)]
struct Reply {
    id: Option<String>,
    error: Option<Box<RawValue>>,
}

pub(super) async fn complete(
    client: &ProxiedClient,
    params: Option<&BTreeMap<String, Box<RawValue>>>,
    data: JsonObject,
) -> Result<MessagesOutcome, AgentError> {
    let request: Request = transcode(&data)?;
    let settings: Settings = transcode(&params)?;
    let headers = validate_environment(&settings.headers, settings.api_key.as_ref());
    let body = transform_request(&request.messages, &Options::new(), &RandomIds)?;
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
    let reply: Reply = serde_json::from_slice(&upstream.body)?;
    if reply.error.is_some() {
        return Err(AgentError::Refused(502));
    }
    let response: A2aResponse = serde_json::from_slice(&upstream.body)?;
    let text = extract_text_from_a2a_response(&response, MAX_TEXT_DEPTH)?;
    answer_message(reply.id.unwrap_or(body.id), request, text)
}

fn answer_message(
    id: String,
    request: Request,
    text: String,
) -> Result<MessagesOutcome, AgentError> {
    let record = ResponseRecord {
        id,
        model: request.model,
        usage: None,
        choices: vec![ChoiceRecord {
            message: MessageRecord {
                content: Some(text),
                ..MessageRecord::default()
            },
            ..ChoiceRecord::default()
        }],
    };
    let answer = response_message(&record, None, None)?;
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
