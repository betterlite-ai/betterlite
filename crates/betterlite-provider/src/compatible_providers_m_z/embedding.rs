use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, Headers as OpenAiHeaders, Object as OpenAiObject,
};
use betterlite_openai::ovhcloud_embedding::request as ovhcloud;
use betterlite_openai::sambanova_embedding;
use betterlite_prompts::arguments::json::{Json, Object};

use super::identity;
use super::support::{parse_url, prepared, rejected, sensitive};
use crate::openai_dispatch::OpenAi;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use crate::provider::credentials::Purpose;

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
    embedding: &EmbeddingOperation,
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
    let (body, url, headers) = provider_body(provider, embedding, &effective)?;
    prepared(
        &effective,
        embedding.request.model.clone(),
        parse_url(&url)?,
        sensitive(&headers)?,
        &body,
    )
    .map(PreparedRequest::Embedding)
}

fn provider_body(
    provider: ProviderId,
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<(Object, String, OpenAiHeaders), OperationError> {
    let input: Json = convert(&embedding.request.input)?;
    let empty = OpenAiHeaders::new();
    let key = deployment.api_key.as_ref();
    if provider == ProviderId::Sambanova {
        let mut requested: OpenAiObject = convert(&embedding.request)?;
        requested.remove("model");
        requested.remove("input");
        let optional = sambanova_embedding::map_openai_params(&requested, OpenAiObject::new());
        let payload = sambanova_embedding::transform_embedding_request(
            &embedding.model,
            &convert(&input)?,
            &optional,
        );
        let body: Object = convert(payload)?;
        let url =
            sambanova_embedding::get_complete_url(Some(&deployment.api_base)).map_err(rejected)?;
        let headers = sambanova_embedding::validate_environment(&empty, key, None);
        Ok((body, url, headers))
    } else {
        let mut requested: Object = convert(&embedding.request)?;
        requested.shift_remove("model");
        requested.shift_remove("input");
        let optional = ovhcloud::map_openai_params(&requested, Object::new());
        let body = ovhcloud::transform_embedding_request(&embedding.model, &input, &optional);
        let url = ovhcloud::complete_url(Some(&deployment.api_base));
        let headers = ovhcloud::validate_environment(&empty, key, None);
        Ok((body, url, headers))
    }
}
