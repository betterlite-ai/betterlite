use std::future::ready;

use betterlite_context::chat_config_selection::azure::is_o_series_model;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::entry::ModelFields;
use betterlite_models::model_capability_predicates::CapabilityRequest;

use crate::openai_base_config::{CatalogCapabilities, ModelFamily, Object, azure_model_family};
use crate::reasoning_effort_capability::declared::effort_wire_name;
use crate::reasoning_models::{
    DropParams, ProviderResolution, ReasoningCapabilities, ReasoningError, ResolvedModel, o_series,
};
use crate::text_completion_execution::catalog::CompletionCatalog;

#[derive(Clone, Copy)]
pub struct Capabilities<'catalog>(&'catalog ModelCatalog);

pub struct Reasoning<'call> {
    pub model: &'call str,
    pub flags: Capabilities<'call>,
    pub catalog: CatalogCapabilities,
}

impl<'call> Reasoning<'call> {
    #[must_use]
    pub fn azure(model: &'call str, catalog: &'call ModelCatalog) -> Option<Self> {
        if !is_o_series_model(model) && azure_model_family(model) != ModelFamily::GptReasoning {
            return None;
        }
        let sets = CompletionCatalog::new(catalog);
        Some(Self {
            model,
            flags: Capabilities(catalog),
            catalog: CatalogCapabilities {
                chat_models: sets.chat_models,
                text_models: sets.text_models,
            },
        })
    }

    pub async fn map_o_series(
        &self,
        non_default_params: &mut Object,
        optional_params: &mut Object,
        drop_params: DropParams,
    ) -> Result<(), ReasoningError> {
        let mut mapping = o_series::Mapping {
            model: self.model,
            catalog: &self.catalog,
            drop_params,
            non_default_params,
            optional_params,
        };
        let mut flags = self.flags;
        let mut resolver = flags;
        o_series::map_params(&mut flags, &mut resolver, &mut mapping).await
    }
}

impl Capabilities<'_> {
    fn fields(&self, model: &str) -> Option<&ModelFields> {
        let key = self.0.lookup.get(model)?;
        self.0.entries.get(key.as_ref()).map(|entry| &entry.fields)
    }

    fn flag(self, model: &str, key: &str) -> Option<bool> {
        let flags = &self.fields(model)?.capabilities;
        match key {
            "supports_reasoning" => flags.reasoning.supports_reasoning,
            "supports_none_reasoning_effort" => flags.reasoning.supports_none_reasoning_effort,
            "supports_minimal_reasoning_effort" => flags.reasoning.supports_min_reasoning_effort,
            "supports_low_reasoning_effort" => flags.reasoning.supports_low_reasoning_effort,
            "supports_xhigh_reasoning_effort" => flags.reasoning.supports_xhigh_reason_effort,
            "supports_function_calling" => flags.tooling.supports_function_calling,
            "supports_parallel_function_calling" => flags.tooling.supports_parallel_calls,
            "supports_tool_choice" => flags.tooling.supports_tool_choice,
            _ => None,
        }
    }
}

impl ProviderResolution for Capabilities<'_> {
    fn resolve_provider(&mut self, model: &str) -> Option<ResolvedModel> {
        let found = self.0.metadata(model)?;
        Some(ResolvedModel {
            model: found.model.to_owned(),
            provider: found.provider.to_owned(),
        })
    }
}

impl ReasoningCapabilities for Capabilities<'_> {
    fn supports_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(self.flag(request.model, key) == Some(true))
    }

    fn declared_value_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        let effort = self
            .fields(request.model)
            .and_then(|fields| fields.metadata.default_reasoning_effort);
        ready(
            effort
                .filter(|_| key == "default_reasoning_effort")
                .map(|level| effort_wire_name(level).to_owned()),
        )
    }

    fn is_explicitly_disabled_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(self.flag(request.model, key) == Some(false))
    }

    fn supports_response_schema(
        &mut self,
        request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = bool> + Send {
        ready(self.fields(request.model).is_some_and(|fields| {
            fields.capabilities.tooling.supports_response_schema == Some(true)
        }))
    }

    fn catalogue_declares_default(&mut self) -> bool {
        self.0
            .entries
            .values()
            .any(|entry| entry.fields.metadata.default_reasoning_effort.is_some())
    }
}
