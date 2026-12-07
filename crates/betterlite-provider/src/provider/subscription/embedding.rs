use betterlite_core::api::copilot_embedding::request::{
    map_openai_params, transform_embedding_request,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use http::Method;
use url::Url;

use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::transform_retry::TransformRetry;

use super::{
    Subscription, SubscriptionOperation, SubscriptionPrepared, failure, headers, unavailable,
};

// the executor's embedding path caps a provider answer at 32 MiB
const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

pub(super) fn prepare(operation: &EmbeddingOperation) -> Result<PreparedRequest, OperationError> {
    let wire = serde_json::to_value(&operation.request)
        .map_err(|source| OperationError::Encode { source })?;
    let object = serde_json::from_value::<PromptJson>(wire)
        .map_err(|source| OperationError::Encode { source })?;
    let PromptJson::Object(non_default) = object else {
        return Err(failure(String::from(
            "the embedding request did not serialize as an object",
        )));
    };
    // GithubCopilotEmbeddingConfig.map_openai_params keeps the four parameters it declares
    let mut optional = PromptObject::new();
    map_openai_params(&non_default, &mut optional);
    // the request transform writes model and input first, so the optional parameters may replace both
    let body = transform_embedding_request(&operation.model, &operation.request.input, &optional);
    let bytes = serde_json::to_vec(&PromptJson::Object(body))
        .map_err(|source| OperationError::Encode { source })?;
    let prepared = SubscriptionPrepared {
        member: Subscription::GithubCopilot,
        operation: SubscriptionOperation::Embedding(Box::new(operation.clone())),
        stream: false,
        body: bytes,
        client_model: operation.request.model.clone(),
        extra_headers: None,
    };
    Ok(PreparedRequest::Subscription(prepared))
}

pub(super) async fn execute(
    prepared: &SubscriptionPrepared,
    operation: &EmbeddingOperation,
    client: &ProxiedClient,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let runtime = deployment.subscription.as_deref().ok_or_else(unavailable)?;
    let authenticated = headers::copilot_embedding(runtime, deployment, &operation.model).await?;
    let url = Url::parse(&authenticated.url).map_err(|source| {
        failure(format!(
            "the subscription URL {} cannot be read: {source}",
            authenticated.url
        ))
    })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers: authenticated.headers,
            body: prepared.body.clone(),
            deadline: deployment.timeout,
            body_limit: Some(EMBEDDING_BODY_LIMIT),
        },
        retry: TransformRetry::DISABLED,
        client_model: prepared.client_model.clone(),
    };
    chat.send(client, false).await
}
