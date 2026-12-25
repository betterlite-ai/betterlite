use std::{collections::BTreeMap, error::Error as StdError};

use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::deployment::vertex::VertexChatFailure;
use http::HeaderMap;
use serde::Serialize;

use crate::operation::OperationError;

// the error body LiteLLM's exception mapper writes for a provider error the handler raised itself
#[derive(Serialize)]
struct Envelope<'body> {
    error: &'body ProxyErrorBody,
}

pub(crate) fn failure(failure: VertexChatFailure) -> OperationError {
    match failure {
        VertexChatFailure::Provider {
            status,
            headers,
            body,
        } => OperationError::Provider {
            response: Box::new(UpstreamResponse {
                status,
                headers: *headers,
                body,
            }),
        },
        VertexChatFailure::Timeout => OperationError::Timeout,
        VertexChatFailure::Transport { source } => OperationError::Http { source },
        VertexChatFailure::Encode { source } => OperationError::Encode { source },
        VertexChatFailure::Rejected {
            status, message, ..
        } => OperationError::Provider {
            response: Box::new(UpstreamResponse {
                status,
                headers: HeaderMap::new(),
                body: envelope(status, &message),
            }),
        },
        VertexChatFailure::Unsupported { operation } => OperationError::UnsupportedOperation {
            provider: String::from("vertex_ai"),
            operation: String::from(operation),
        },
    }
}

// a rejected call logs the typed cause and its whole chain before the client sees only its Display text
pub(crate) fn warn_rejection(error: &(dyn StdError + 'static)) {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    tracing::warn!(error = %chain, "the vertex dispatch rejected the call");
}

// LiteLLM's type and code for a status, with no param and a message the caller can read
pub(crate) fn envelope(status: u16, message: &str) -> Vec<u8> {
    let body = ProxyErrorBody {
        message: message.to_owned(),
        error_type: String::from(openai_error_type_for(status)),
        param: None,
        code: status.to_string(),
        provider_specific_fields: BTreeMap::new(),
    };
    serde_json::to_vec(&Envelope { error: &body }).unwrap_or_default()
}
