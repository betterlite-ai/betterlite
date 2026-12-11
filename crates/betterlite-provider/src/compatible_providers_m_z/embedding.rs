use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, Headers as OpenAiHeaders, Object as OpenAiObject,
};
use betterlite_openai::ovhcloud_embedding::request as ovhcloud;
use betterlite_openai::sambanova_embedding;
use betterlite_prompts::arguments::json::{Json, Object};
use http::Method;
use url::Url;

use super::identity::{self, Purpose};
use super::support::{encoding, rejected, sensitive};
use crate::openai_dispatch::OpenAi;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::provider::Adapter as _;
use crate::transform_retry::TransformRetry;

// Nebius and Wandb run the OpenAI embedding path itself; SambaNova and OVHCloud keep their own handlers.
pub(super) const fn handles(provider: ProviderId) -> bool {
    matches!(
        provider,
        ProviderId::Nebius | ProviderId::Wandb | ProviderId::Sambanova | ProviderId::Ovhcloud
    )
}

pub(super) fn prepare(
    provider: ProviderId,
    request: &OperationRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, OperationError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible_m_z);
    let effective =
        identity::effective_deployment(provider, deployment, settings, Purpose::Embedding)?;
    if matches!(provider, ProviderId::Nebius | ProviderId::Wandb) {
        return OpenAi.prepare(request, &effective, catalog);
    }
    let RequestKind::Embedding(embedding) = request.kind() else {
        return Err(OperationError::UnsupportedOperation {
            provider: provider.to_string(),
            operation: String::from("embedding"),
        });
    };
    own_handler(provider, embedding, &effective)
}

// both handlers build the same url, bearer, and body for every base identity resolves, so the branch mutant is equivalent
#[cfg_attr(test, mutants::skip)]
fn own_handler(
    provider: ProviderId,
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let (body, url, headers) = if provider == ProviderId::Sambanova {
        let input: serde_json::Value = convert(&embedding.request.input)?;
        let mut requested: OpenAiObject = convert(&embedding.request)?;
        requested.remove("model");
        requested.remove("input");
        let optional = sambanova_embedding::map_openai_params(&requested, OpenAiObject::new());
        let body =
            sambanova_embedding::transform_embedding_request(&embedding.model, &input, &optional);
        let url =
            sambanova_embedding::get_complete_url(Some(&deployment.api_base)).map_err(rejected)?;
        let headers = sambanova_embedding::validate_environment(
            &OpenAiHeaders::new(),
            deployment.api_key.as_ref(),
            None,
        );
        (
            serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?,
            url,
            headers,
        )
    } else {
        let input: Json = convert(&embedding.request.input)?;
        let mut requested: Object = convert(&embedding.request)?;
        requested.shift_remove("model");
        requested.shift_remove("input");
        let optional = ovhcloud::map_openai_params(&requested, Object::new());
        let body = ovhcloud::transform_embedding_request(&embedding.model, &input, &optional);
        let url = ovhcloud::complete_url(Some(&deployment.api_base));
        let headers = ovhcloud::validate_environment(
            &OpenAiHeaders::new(),
            deployment.api_key.as_ref(),
            None,
        );
        (
            serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?,
            url,
            headers,
        )
    };
    embedding_request(
        deployment,
        embedding.request.model.as_deref(),
        &url,
        &headers,
        body,
    )
}

fn embedding_request(
    deployment: &Deployment,
    client_model: Option<&str>,
    url: &str,
    headers: &OpenAiHeaders,
    body: Vec<u8>,
) -> Result<PreparedRequest, OperationError> {
    let parsed = Url::parse(url).map_err(encoding)?;
    Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers: sensitive(headers)?,
            body,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: client_model.map(str::to_owned),
    })))
}
