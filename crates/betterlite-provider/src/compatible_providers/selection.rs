use super::error::BindingError;
use betterlite_context::bedrock_config_selection::chat::BedrockRoute;
use betterlite_context::chat_config_selection::facts::{BedrockFacts, ModelFamilyProbe};
use betterlite_context::chat_config_selection::selection::{ChatConfigRequest, select_chat_config};
use betterlite_context::chat_config_selection::table::ProviderConfigTable;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_context::chat_config_selection::vertex::VertexModelLists;
use betterlite_core::compatible_providers::DescriptorProjection;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::json_provider_policy::ChatPolicy;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ModelFamily, azure_model_family, is_o_series_model, model_family,
};

struct Families<'catalog>(&'catalog CatalogCapabilities);
impl ModelFamilyProbe for Families<'_> {
    fn openai_o_series(&self, model: &str) -> bool {
        is_o_series_model(model, self.0)
    }
    fn openai_gpt_5(&self, model: &str) -> bool {
        matches!(model_family(model, self.0), ModelFamily::GptReasoning)
    }
    fn openai_catalog_model(&self, model: &str) -> bool {
        self.0.is_catalog_model(model)
    }
    fn azure_gpt_5(&self, model: &str) -> bool {
        matches!(azure_model_family(model), ModelFamily::GptReasoning)
    }
}

pub(super) fn select(
    provider: ProviderId,
    model: &str,
    catalog: &CatalogCapabilities,
) -> Result<Option<ChatPolicy>, BindingError> {
    let registry = JSONProviderRegistry::load();
    let request = ChatConfigRequest {
        model,
        provider,
        base_model: None,
        families: &Families(catalog),
        bedrock: BedrockFacts {
            route: BedrockRoute::Invoke,
            invoke_provider: None,
            base_model: model,
        },
        vertex: VertexModelLists::default(),
        json_providers: &DescriptorProjection {
            registry: &registry,
        },
    };
    let selected = select_chat_config(&request, &mut ProviderConfigTable { rows: None })?;
    if selected.is_some_and(|selection| selection.tag == ChatConfigTag::JsonProvider) {
        return Ok(registry
            .get(&provider.to_string())
            .map(|descriptor| ChatPolicy {
                descriptor: descriptor.clone(),
            }));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "tests/selection.rs"]
mod tests;
