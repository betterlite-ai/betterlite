use std::collections::HashMap;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_context::chat_config_selection::azure::is_o_series_model;
use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::model_capability_predicates::CapabilityRequest;
use betterlite_models::model_catalog_keys::strip_model_name;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogSnapshot, derived::CatalogDerived};
use indexmap::IndexSet;
use serde::Deserialize;

use crate::openai_base_config::{CatalogCapabilities, ModelFamily, Object, azure_model_family};
use crate::reasoning_effort_capability::declared::effort_wire_name;
use crate::reasoning_models::{
    DropParams, ProviderResolution, ReasoningCapabilities, ReasoningError, ResolvedModel,
    copy_supported, effort_level, gpt_5, o_series,
};
use crate::text_completion_execution::catalog::CompletionCatalog;

pub struct Capabilities<'catalog> {
    pub catalog: &'catalog ModelCatalog,
    pub source: Option<&'catalog ModelCostMap>,
    pub index: Arc<Mutex<Option<OrderedKeys>>>,
}

pub type KeyCache = CatalogDerived<Mutex<Option<OrderedKeys>>>;

type OrderedKeys = HashMap<String, String>;

#[derive(Deserialize)]
struct Aliases {
    #[serde(default)]
    aliases: Vec<String>,
}

pub struct Reasoning<'call> {
    pub model: &'call str,
    pub flags: Capabilities<'call>,
    pub catalog: CatalogCapabilities,
}

impl<'call> Reasoning<'call> {
    #[must_use]
    pub fn azure(model: &'call str, flags: Capabilities<'call>) -> Option<Self> {
        if !is_o_series_model(model) && azure_model_family(model) != ModelFamily::GptReasoning {
            return None;
        }
        Some(Self::for_model(model, flags, None))
    }

    #[must_use]
    pub fn for_model(
        model: &'call str,
        flags: Capabilities<'call>,
        known: Option<&CompletionCatalog>,
    ) -> Self {
        let sets = known
            .cloned()
            .unwrap_or_else(|| CompletionCatalog::new(flags.catalog));
        Self {
            model,
            flags,
            catalog: CatalogCapabilities {
                chat_models: sets.chat_models,
                text_models: sets.text_models,
            },
        }
    }

    pub fn map_gpt<Mapper, Error>(
        &self,
        lookup: &str,
        input: &mut Object,
        drop_params: DropParams,
        map: Mapper,
    ) -> Result<Object, Error>
    where
        Mapper: FnOnce(&mut gpt_5::Mapping<'_>) -> Result<(), Error>,
    {
        // Azure only copies the inputs when filtering unsupported none, so later overrides see the original.
        let mut filtered;
        let non_default_params = if drop_params.request
            && effort_level(input.get("reasoning_effort")) == Some("none")
            && self.flags.flag(lookup, "supports_none_reasoning_effort") != Some(true)
        {
            filtered = input.clone();
            filtered.remove("reasoning_effort");
            &mut filtered
        } else {
            input
        };
        let mut mapped = Object::new();
        map(&mut gpt_5::Mapping {
            model: self.model,
            catalog: &self.catalog,
            drop_params,
            non_default_params,
            optional_params: &mut mapped,
        })?;
        Ok(mapped)
    }

    pub async fn map_o_series(
        &self,
        non_default_params: &mut Object,
        drop_params: DropParams,
        supported: &[&str],
    ) -> Result<Object, ReasoningError> {
        let mut optional_params = Object::new();
        let mut mapping = o_series::Mapping {
            model: self.model,
            catalog: &self.catalog,
            drop_params,
            non_default_params,
            optional_params: &mut optional_params,
        };
        let mut flags = &self.flags;
        let mut resolver = flags;
        o_series::map_params(&mut flags, &mut resolver, &mut mapping).await?;
        // Azure uses its own supported names for the final copy, including tools on custom deployments.
        optional_params.retain(|name, _| !non_default_params.contains_key(name));
        copy_supported(non_default_params, &mut optional_params, supported);
        Ok(optional_params)
    }
}

impl<'catalog> Capabilities<'catalog> {
    #[must_use]
    pub fn live(snapshot: &'catalog Arc<CatalogSnapshot>, cache: &KeyCache) -> Self {
        Self {
            catalog: &snapshot.catalog,
            source: Some(&snapshot.cost_map),
            index: cache.get(snapshot, |_, _| Mutex::default()),
        }
    }

    fn ordered(&self) -> OrderedKeys {
        // LiteLLM appends aliases after the canonical rows, preserving declaration order in both.
        let mut names = IndexSet::new();
        if let Some(source) = self.source.filter(|source| !source.entries.is_empty()) {
            names.extend(source.entries.keys().cloned());
            let rows = source.entries.values();
            let declared = rows.filter_map(|row| serde_json::from_str::<Aliases>(row.get()).ok());
            names.extend(declared.flat_map(|row| row.aliases));
        } else {
            names.extend(self.catalog.lookup.keys().cloned());
        }
        names
            .into_iter()
            .map(|name| (name.to_lowercase(), name))
            .collect()
    }

    fn entry(&self, name: &str) -> Option<&'catalog CatalogEntry> {
        let lookup = &self.catalog.lookup;
        let canonical = lookup.get(name).or_else(|| {
            let mut index = self.index.lock().unwrap_or_else(PoisonError::into_inner);
            let ordered = index.get_or_insert_with(|| self.ordered());
            lookup.get(ordered.get(&name.to_lowercase())?)
        })?;
        self.catalog.entries.get(canonical.as_ref())
    }

    fn declared<Value, Read>(&self, model: &str, read: Read) -> Option<Value>
    where
        Read: Fn(&CatalogEntry) -> Option<Value>,
    {
        let Some((provider, name)) = model.split_once('/') else {
            return read(self.entry(model)?);
        };
        let stripped = strip_model_name(name, Some(provider), get_bedrock_base_model);
        let qualified = format!("{provider}/{stripped}");
        let candidates = [model, name, &qualified, &stripped];
        let primary = candidates
            .into_iter()
            .filter_map(|key| self.entry(key))
            .find(|entry| {
                let declared = &entry.fields.metadata.litellm_provider;
                declared.is_empty() || declared == provider
            })?;
        read(primary).or_else(|| self.entry(name).and_then(read))
    }

    // get_llm_provider names a bare model's provider, and the model info lookup then reads the qualified row first.
    fn lookup_name(&self, request: &CapabilityRequest<'_>) -> String {
        if request.model.contains('/') {
            return request.model.to_owned();
        }
        let provider = request.custom_llm_provider.map(str::to_owned).or_else(|| {
            self.entry(request.model)
                .map(|entry| entry.fields.metadata.litellm_provider.clone())
        });
        provider.filter(|name| !name.is_empty()).map_or_else(
            || request.model.to_owned(),
            |name| format!("{name}/{}", request.model),
        )
    }

    fn flag(&self, model: &str, key: &str) -> Option<bool> {
        self.declared(model, |entry| {
            // The typed flags already declare their wire keys and omit absent values.
            let flags = serde_json::to_value(&entry.fields.capabilities).ok()?;
            flags.get(key)?.as_bool()
        })
    }
}

impl ProviderResolution for &Capabilities<'_> {
    fn resolve_provider(&mut self, model: &str) -> Option<ResolvedModel> {
        let found = self.entry(model)?;
        Some(ResolvedModel {
            model: found.name.clone(),
            provider: found.fields.metadata.litellm_provider.clone(),
        })
    }
}

impl ReasoningCapabilities for &Capabilities<'_> {
    fn supports_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(self.flag(&self.lookup_name(request), key) == Some(true))
    }

    fn declared_value_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        let declared = self.declared(&self.lookup_name(request), |entry| {
            entry.fields.metadata.default_reasoning_effort
        });
        ready(
            declared
                .filter(|_| key == "default_reasoning_effort")
                .map(|level| effort_wire_name(level).to_owned()),
        )
    }

    fn is_explicitly_disabled_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(self.flag(&self.lookup_name(request), key) == Some(false))
    }

    async fn supports_response_schema(&mut self, request: &CapabilityRequest<'_>) -> bool {
        self.supports_factory(request, "supports_response_schema")
            .await
    }

    fn catalogue_declares_default(&mut self) -> bool {
        self.catalog
            .entries
            .values()
            .any(|entry| entry.fields.metadata.default_reasoning_effort.is_some())
    }
}
