#![cfg(test)]

use super::{ApiBinding, ApiEndpoint, DescriptorProjection, api_binding};
use betterlite_context::chat_config_selection::json_provider::{
    JsonProviderLookup, JsonProviderProjection as _,
};
use betterlite_models::compatible_api_selection::{
    CompatibleApiPolicy, MessagesApiPolicy, ResponsesApiPolicy,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;

#[test]
fn compatible_descriptor_projection_marks_only_registered_json_providers() {
    let registry = JSONProviderRegistry::load();
    let projection = DescriptorProjection {
        registry: &registry,
    };

    assert_eq!(
        projection.lookup(ProviderId::Publicai),
        JsonProviderLookup::Record
    );
    assert_eq!(
        projection.lookup(ProviderId::Deepseek),
        JsonProviderLookup::Absent
    );
}

#[test]
fn compatible_api_bindings_keep_native_and_descriptor_policies_distinct() {
    let registry = JSONProviderRegistry::load();

    assert_eq!(
        api_binding(ProviderId::Cometapi, ApiEndpoint::Embeddings, &registry),
        Some(ApiBinding::Native(CompatibleApiPolicy::CometapiEmbedding)),
    );
    assert_eq!(
        api_binding(ProviderId::Deepinfra, ApiEndpoint::Rerank, &registry),
        Some(ApiBinding::Native(CompatibleApiPolicy::DeepinfraRerank)),
    );
    assert_eq!(
        api_binding(ProviderId::Deepseek, ApiEndpoint::Messages, &registry),
        Some(ApiBinding::Messages(MessagesApiPolicy::Deepseek)),
    );
    assert_eq!(
        api_binding(ProviderId::Publicai, ApiEndpoint::Responses, &registry),
        None,
    );
    assert_eq!(
        api_binding(ProviderId::Prism, ApiEndpoint::Responses, &registry),
        Some(ApiBinding::Responses(ResponsesApiPolicy::Json(
            ProviderId::Prism
        ))),
    );
    assert_eq!(
        api_binding(ProviderId::ScxAi, ApiEndpoint::Responses, &registry),
        None,
    );
}

mod responses;
