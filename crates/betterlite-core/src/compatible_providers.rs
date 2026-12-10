use betterlite_context::chat_config_selection::json_provider::{
    JsonProviderLookup, JsonProviderProjection,
};
use betterlite_models::compatible_api_selection::{
    self, CompatibleApiPolicy, MessagesApiPolicy, ProviderIdentity, ResponsesApiPolicy,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::{JSONProviderRegistry, ProviderDescriptor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiEndpoint {
    Embeddings,
    Images,
    Messages,
    Rerank,
    Responses,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiBinding {
    JsonProvider(ProviderId),
    Native(CompatibleApiPolicy),
    Messages(MessagesApiPolicy),
    Responses(ResponsesApiPolicy),
}

pub struct DescriptorProjection<'registry> {
    registry: &'registry JSONProviderRegistry,
}

impl<'registry> DescriptorProjection<'registry> {
    #[must_use]
    pub const fn new(registry: &'registry JSONProviderRegistry) -> Self {
        Self { registry }
    }
}

impl JsonProviderProjection for DescriptorProjection<'_> {
    fn lookup(&self, provider: ProviderId) -> JsonProviderLookup {
        if json_descriptor(self.registry, provider).is_some() {
            JsonProviderLookup::Record
        } else {
            JsonProviderLookup::Absent
        }
    }
}

#[must_use]
pub fn json_descriptor<'registry>(
    registry: &'registry JSONProviderRegistry,
    provider: ProviderId,
) -> Option<&'registry ProviderDescriptor> {
    registry.get(&provider.to_string())
}

#[must_use]
pub fn api_supported(descriptor: &ProviderDescriptor, endpoint: &str) -> bool {
    descriptor
        .config
        .supported_endpoints
        .iter()
        .any(|supported| supported == endpoint)
}

#[must_use]
pub fn api_binding(
    provider: ProviderId,
    endpoint: ApiEndpoint,
    registry: &JSONProviderRegistry,
) -> Option<ApiBinding> {
    let identity = ProviderIdentity::Enum(provider);
    match endpoint {
        ApiEndpoint::Embeddings => compatible_api_selection::embedding_api_policy(provider)
            .map(ApiBinding::Native)
            .or_else(|| json_binding(provider, endpoint, registry)),
        ApiEndpoint::Images => compatible_api_selection::image_generation_api_policy(provider)
            .map(ApiBinding::Native)
            .or_else(|| json_binding(provider, endpoint, registry)),
        ApiEndpoint::Messages => compatible_api_selection::messages_api_policy(provider, registry)
            .map(ApiBinding::Messages),
        ApiEndpoint::Rerank => compatible_api_selection::rerank_api_policy(provider)
            .map(ApiBinding::Native)
            .or_else(|| json_binding(provider, endpoint, registry)),
        ApiEndpoint::Responses => {
            compatible_api_selection::responses_api_policy(identity, |_| None, registry)
                .map(ApiBinding::Responses)
        }
    }
}

fn json_binding(
    provider: ProviderId,
    endpoint: ApiEndpoint,
    registry: &JSONProviderRegistry,
) -> Option<ApiBinding> {
    let descriptor = json_descriptor(registry, provider)?;
    let endpoint = match endpoint {
        ApiEndpoint::Embeddings => "/v1/embeddings",
        ApiEndpoint::Images => "/v1/images/generations",
        ApiEndpoint::Messages => "/v1/messages",
        ApiEndpoint::Rerank => "/v1/rerank",
        ApiEndpoint::Responses => "/v1/responses",
    };
    api_supported(descriptor, endpoint).then_some(ApiBinding::JsonProvider(provider))
}

#[cfg(test)]
mod tests;
