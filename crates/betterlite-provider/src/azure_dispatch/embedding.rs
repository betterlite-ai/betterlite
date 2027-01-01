use crate::openai_dispatch::headers::Transport;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::body::headers::sources::mark_sensitive;
use crate::prepared::deployment::Deployment;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_prompts::arguments::json::{Json, Object};

use super::{Azure, EMBEDDING_KEYS, call, call_request, credentials, prepared};

// the live prepare of an embedding whose azure_ad_token and header maps travel beside the request, so no Debug type holds them
pub(crate) async fn prepare_with_deployment(
    azure: &Azure,
    request: &OperationRequest,
    deployment: &Deployment,
    transport: Transport,
) -> Result<PreparedRequest, OperationError> {
    let mut call = call_request(request, deployment)?;
    if let call::Request::Embedding(embedding) = &mut call {
        let given = &mut embedding.credentials;
        given.azure_ad_token = given.azure_ad_token.take().or(transport.token);
        given
            .headers
            .get_or_insert_default()
            .extend(transport.headers);
    }
    let composition = azure.call_composition(&call).await?;
    let mut sent = prepared(&composition, call)?;
    if let PreparedRequest::Embedding(chat) = &mut sent {
        mark_sensitive(&mut chat.http.headers);
    }
    Ok(sent)
}
pub(super) fn embedding_call(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<call::EmbeddingCall, OperationError> {
    let mut request: EmbeddingRequest = embedding.request.clone();
    let mut passthrough = Object::new();
    for name in EMBEDDING_KEYS.split(' ') {
        if let Some(value) = request.passthrough.shift_remove(name) {
            let parsed: Json = serde_json::from_value(value)
                .map_err(|source| OperationError::Encode { source })?;
            passthrough.insert(name.to_owned(), parsed);
        }
    }
    let credentials = credentials(&mut passthrough, deployment)?;
    Ok(call::EmbeddingCall {
        model: embedding.model.clone(),
        request,
        credentials,
    })
}
