use std::fmt::Display;
use std::io;

use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use http::HeaderMap;
use indexmap::IndexMap;
use serde_json::Error as JsonError;

use crate::operation::{
    ChatOperation, EmbeddingOperation, OperationError, OperationRequest, OperationResult,
    RequestKind,
};
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;

mod chat;
mod embedding;
mod headers;
mod reply;
mod stream;
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subscription {
    Chatgpt,
    GithubCopilot,
}

impl Subscription {
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Chatgpt => "chatgpt",
            Self::GithubCopilot => "github_copilot",
        }
    }
}

#[derive(Debug, Clone)]
pub enum SubscriptionOperation {
    Chat(Box<ChatOperation>),
    Embedding(Box<EmbeddingOperation>),
}

// What prepare keeps for the async half: the member, operation, stream flag, body and caller extra_headers.
#[derive(Debug, Clone)]
pub struct SubscriptionPrepared {
    pub member: Subscription,
    pub operation: SubscriptionOperation,
    pub stream: bool,
    pub body: Vec<u8>,
    pub client_model: Option<String>,
    pub extra_headers: Option<Headers>,
}

impl Adapter for Subscription {
    const NAME: &'static str = "subscription";

    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "chatgpt" => Some(Self::Chatgpt),
            "github_copilot" => Some(Self::GithubCopilot),
            _other => None,
        }
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        if deployment.subscription.is_none() {
            return Err(unavailable());
        }
        match request.kind() {
            RequestKind::Chat(operation) => {
                chat::prepare(*self, operation, false, deployment, catalog)
            }
            RequestKind::Stream(operation) => {
                chat::prepare(*self, operation, true, deployment, catalog)
            }
            RequestKind::Embedding(operation) => match self {
                Self::GithubCopilot => embedding::prepare(operation),
                Self::Chatgpt => Err(unsupported(*self, "embedding")),
            },
            RequestKind::Other => Err(unsupported(*self, "provider endpoint")),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        let PreparedRequest::Subscription(subscription) = prepared else {
            return Err(unavailable());
        };
        match (&subscription.operation, subscription.stream) {
            (SubscriptionOperation::Chat(operation), stream) => {
                chat::execute(subscription, operation, stream, client, deployment).await
            }
            (SubscriptionOperation::Embedding(operation), _stream) => {
                embedding::execute(subscription, operation, client, deployment).await
            }
        }
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        let PreparedRequest::Subscription(subscription) = prepared else {
            return Err(unavailable());
        };
        reply::decode(subscription, upstream)
    }
}

pub(crate) fn unavailable() -> OperationError {
    OperationError::UnavailableAdapter {
        provider: String::from(Subscription::NAME),
    }
}

fn unsupported(member: Subscription, operation: &str) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: member.slug().to_owned(),
        operation: operation.to_owned(),
    }
}

// A failure betterlite raises itself, before or after the provider answered; the text names no token.
pub(crate) fn failure(message: String) -> OperationError {
    OperationError::Encode {
        source: JsonError::io(io::Error::other(message)),
    }
}

// A typed token or transform failure keeps the leaf status and text as the provider answer the client sees.
pub(crate) fn provider_error(status: u16, message: &dyn Display) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: message.to_string().into_bytes(),
        }),
    }
}

// completion() lifts extra_headers out of the optional parameters, so they never travel in the body.
pub(crate) fn take_extra_headers(
    body: &mut IndexMap<String, JsonValue>,
) -> Result<Option<Headers>, OperationError> {
    let Some(value) = body.shift_remove("extra_headers") else {
        return Ok(None);
    };
    if value == JsonValue::Null {
        return Ok(None);
    }
    let headers: Headers = convert(value)?;
    Ok(Some(headers))
}
