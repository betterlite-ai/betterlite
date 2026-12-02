use betterlite_openai::chat_choices::endpoint;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::oobabooga;
use betterlite_openai::openai_base_config::{Headers as OpenAiHeaders, Object as OpenAiObject};
use betterlite_prompts::arguments::json::{Json, Object};
use http::Method;
use url::Url;

use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::transform_retry::TransformRetry;

use super::super::{failure, flatten_extra, missing_base, raised, sensitive_credentials};
use super::Compatible;

// the executor's embedding path caps a provider answer at 32 MiB
const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

// hosted_vllm's provider config: its own headers and URL, then its embedding transform.
pub(super) fn hosted_vllm_request(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    compatible: &Compatible,
    runtime: &SelfHostedRuntime,
) -> Result<PreparedRequest, OperationError> {
    let environment = &runtime.environment;
    let headers = hosted_vllm::embedding::validate_environment(
        &OpenAiHeaders::new(),
        compatible.api_key.as_ref(),
        environment,
    );
    let url = hosted_vllm::embedding::get_complete_url(compatible.api_base.as_deref(), environment)
        .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
    let options: OpenAiObject = body::convert(&compatible.optional_params)?;
    let transformed = hosted_vllm::embedding::transform_embedding_request(
        &deployment.model,
        &compatible.input,
        &options,
    );
    let mut body: Object = body::convert(transformed)?;
    flatten_extra(&mut body)?;
    prepared(&url, &headers, &body, deployment, operation)
}

// xinference is an OpenAI embedding: {api_base}/embeddings with the Bearer key the arm resolved.
pub(super) fn xinference_request(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    compatible: Compatible,
) -> Result<PreparedRequest, OperationError> {
    let base = compatible
        .api_base
        .ok_or_else(|| missing_base(SelfHosted::Xinference))?;
    let url = embeddings_url(&base);
    let headers =
        endpoint::validate_environment(compatible.api_key.as_ref(), &OpenAiHeaders::new());
    let mut body = Object::new();
    body.insert(String::from("model"), Json::Text(deployment.model.clone()));
    body.insert(String::from("input"), body::convert(&compatible.input)?);
    body.extend(compatible.optional_params);
    flatten_extra(&mut body)?;
    prepared(&url, &headers, &body, deployment, operation)
}

// oobabooga posts only the input and the optional params, with its Token header and no model.
pub(super) fn oobabooga_request(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    compatible: &Compatible,
) -> Result<PreparedRequest, OperationError> {
    let url = oobabooga::embeddings_url(&deployment.model, compatible.api_base.as_deref())
        .map_err(|error| raised(Some(error.status_code), error.message))?;
    let headers = oobabooga::validate_environment(compatible.api_key.as_ref());
    let body = oobabooga::embedding_body(&compatible.input, &compatible.optional_params)
        .map_err(|error| raised(None, error.to_string()))?;
    prepared(&url, &headers, &body, deployment, operation)
}

fn embeddings_url(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/embeddings") {
        String::from(trimmed)
    } else {
        format!("{trimmed}/embeddings")
    }
}

fn prepared(
    url: &str,
    openai_headers: &OpenAiHeaders,
    body: &Object,
    deployment: &Deployment,
    operation: &EmbeddingOperation,
) -> Result<PreparedRequest, OperationError> {
    let parsed =
        Url::parse(url).map_err(|source| failure(format!("the {url} is not a URL: {source}")))?;
    let headers = sensitive_credentials(
        header_map(openai_headers).map_err(|error| raised(None, error.to_string()))?,
    );
    Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers,
            body: serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?,
            deadline: deployment.timeout,
            body_limit: Some(EMBEDDING_BODY_LIMIT),
        },
        retry: TransformRetry::DISABLED,
        client_model: operation.request.model.clone(),
    })))
}
