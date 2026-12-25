use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_reasoning_route::seams::{
    ProviderLookup, ProviderResolution, ResolvedTarget,
};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve as route_model};
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;

use super::exchange::record_request;
use super::failure::{FailureContext, MessagesFailure};
use super::send::{MessagesTarget, prepared_request, reply};
use super::stream::stream_answer;
use crate::live_catalog::{LiveCatalog, LoadedCatalog};

// The provider B1134 routes every Claude model to, and the provider the beta header rules name.
pub const ANTHROPIC: &str = "anthropic";

// One Anthropic messages host: the client and catalogs every call of it sends with; its target holds the credentials.
pub struct AnthropicMessagesHost {
    pub client: ProxiedClient,
    pub redactor: Redactor,
    // the live cost map; every call loads it once and reads that snapshot and its RawCatalog
    pub catalogs: LiveCatalog,
    pub patterns: CandidatePatterns,
    pub provider_catalog: Catalog,
    pub environment: BTreeMap<String, String>,
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub credentials: GlobalCredentials,
    pub hf: HfConfigClient<NoHfConfig>,
    pub budgets: Budgets,
}

impl AnthropicMessagesHost {
    // The capability stack B1134's request transform asks its questions through.
    #[cfg_attr(test, mutants::skip)]
    pub fn capabilities<'stack>(
        &'stack self,
        loaded: &'stack LoadedCatalog,
        keys: &'stack mut ModelCostKeys,
        resolution: &'stack ResolutionContext<'stack>,
    ) -> CapabilityEnvironment<'stack, NoDynamicMetadata, NoHfConfig> {
        CapabilityEnvironment {
            metadata: MetadataEnvironment {
                model_cost: &loaded.snapshot.cost_map.entries,
                vertex: &loaded.snapshot.cost_map.vertex,
                generalizations: &loaded.snapshot.catalog.generalizations,
                resolution,
                normalizers: NameNormalizers {
                    bedrock_base_model: get_bedrock_base_model,
                    bedrock_routing_prefix: strip_bedrock_routing_prefix,
                    mantle_region_split: split_region_prefix,
                },
            },
            keys,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
            provider_catalog: &self.provider_catalog,
            provider_generation: 0_u64,
        }
    }

    // The resolver's borrowed inputs, rebuilt for every call.
    #[cfg_attr(test, mutants::skip)]
    pub fn resolution<'call>(
        &'call self,
        loaded: &'call LoadedCatalog,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: &loaded.snapshot.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: self.credentials.clone(),
        }
    }

    // The provider half of anthropic_messages_handler over a messages target, the step split that lets a provider subclass the environment and url.
    #[cfg_attr(test, mutants::skip)]
    pub async fn send_to<C>(
        &self,
        call: NativeMessagesCall<C>,
        target: &dyn MessagesTarget,
        logging: Option<&Mutex<LoggingState>>,
    ) -> Result<MessagesEntryResult, MessagesFailure>
    where
        C: Send + Sync,
    {
        let context = FailureContext {
            model: &call.model,
            provider: Some(call.custom_llm_provider.as_str()),
            redactor: &self.redactor,
        };
        let request = prepared_request(self, &call, &context, target).await?;
        record_request(logging, &request);
        let response = self
            .client
            .send_following(request)
            .await
            .map_err(|error| context.transport(&error))?;
        if call.stream {
            stream_answer(&self.client.limits, response, &context, logging).await
        } else {
            reply(&self.client.limits, response, &context, logging).await
        }
    }
}

// get_llm_provider through betterlite's resolver; a model it cannot route is the dispatcher's 400.
impl ProviderResolution for AnthropicMessagesHost {
    #[cfg_attr(test, mutants::skip)]
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        let api_key = lookup
            .api_key
            .map(|text| SecretString::from(text.to_owned()));
        let request = ResolutionRequest {
            model: lookup.model?,
            custom_llm_provider: lookup.custom_llm_provider,
            api_base: lookup.api_base,
            api_key: api_key.as_ref(),
        };
        let loaded = self.catalogs.load();
        let context = self.resolution(&loaded);
        let resolved = route_model(&request, &context).ok()?;
        Some(ResolvedTarget {
            model: resolved.model,
            provider: resolved.provider.slug().to_owned(),
            api_base: resolved.api_base,
        })
    }
}
