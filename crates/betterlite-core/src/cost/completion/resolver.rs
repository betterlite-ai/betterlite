use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use indexmap::IndexMap;

use super::lookup::CatalogLookup;
use crate::cost::call_price::model_names::{PrefetchTarget, bounded_repo_path, names_for};
use crate::cost::context::{CostResponse, IdentityRequest, ProviderInference, billing_model_name};
use crate::cost::prepare::{CompletionBillingInput, ResponseView};
use crate::cost::special::policy::ModelResolver;

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("no provider can be inferred from the model name")]
pub struct NoProvider;

#[derive(Clone, Copy, Debug)]
pub enum MetadataCacheKind {
    Helper,
    Full,
}

impl<Client: ModelInfoClient> CatalogLookup<Client> {
    pub async fn prefetch_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
        region_name: Option<&str>,
    ) {
        let resolution = self.resolution();
        let Ok(names) = names_for(model, custom_llm_provider, region_name, self, &resolution)
        else {
            return;
        };
        self.prefetch_with(
            MetadataCacheKind::Helper,
            &self.hf,
            &names.model,
            &names.provider,
            &resolution,
        )
        .await;
    }

    pub async fn prefetch_with<Transport>(
        &self,
        kind: MetadataCacheKind,
        hf: &HfConfigClient<Transport>,
        model: &str,
        provider: &str,
        resolution: &ResolutionContext<'_>,
    ) where
        Transport: ModelInfoClient,
    {
        let cache = match kind {
            MetadataCacheKind::Helper => &self.cache,
            MetadataCacheKind::Full => &self.full_cache,
        };
        self.prefetch_into(cache, hf, model, provider, resolution)
            .await;
    }

    async fn prefetch_into<Transport>(
        &self,
        cache: &ModelInfoCache,
        hf: &HfConfigClient<Transport>,
        model: &str,
        provider: &str,
        resolution: &ResolutionContext<'_>,
    ) where
        Transport: ModelInfoClient,
    {
        if provider == "huggingface" && !bounded_repo_path(model) {
            return;
        }
        let query = HelperQuery {
            model,
            custom_llm_provider: Some(provider),
            api_base: None,
        };
        let sources = HelperSources {
            environment: &self.environment(resolution),
            dynamic: &NoDynamicMetadata,
            hf,
        };
        let mut keys = ModelCostKeys::default();
        let _result = get_model_info_helper_cached(&query, &sources, &mut keys, cache).await;
    }
}

impl<Client: ModelInfoClient> ModelResolver for CatalogLookup<Client> {
    type Failure = ResolutionError;

    fn resolve_model(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(&request, &self.resolution())
    }
}

impl<Client: ModelInfoClient> ProviderInference for CatalogLookup<Client> {
    type Failure = NoProvider;

    fn inferred_provider(&self, model: &str) -> Result<ProviderIdentity, NoProvider> {
        inferred_provider(model, &self.resolution()).ok_or(NoProvider)
    }
}

enum Rebind {
    Name(Option<String>),
    Invalid,
}

pub fn prefetch_target(
    lookup: &CatalogLookup,
    billing: &CompletionBillingInput<'_>,
) -> Option<PrefetchTarget> {
    let response = response_cost_view(billing.response);
    let identity = IdentityRequest {
        model: billing.model,
        response: response.as_ref(),
        base_model: billing.base_model,
        custom_pricing: billing.custom_pricing,
        custom_llm_provider: billing.custom_llm_provider,
        router_model_id: billing.router_model_id,
        region_name: billing.region_name,
    };
    let model = billing_model_name(&identity, lookup, lookup)?;
    let mut provider = billing.custom_llm_provider.map(str::to_owned);
    let mut region = billing.region_name.map(str::to_owned);
    if !rebind_response(billing.response, &mut provider, &mut region) {
        return None;
    }
    let explicit_pricing = billing.custom_pricing == Some(true) || billing.base_model.is_some();
    let kept_region = if explicit_pricing { None } else { region };
    if provider.is_none() {
        return Some(resolved_target(lookup, model, kept_region));
    }
    Some(PrefetchTarget {
        model,
        provider,
        region: kept_region,
    })
}

fn response_cost_view<'view>(
    response: Option<&'view ResponseView<'view>>,
) -> Option<CostResponse<'view>> {
    match response {
        Some(ResponseView::Typed(typed)) => Some(CostResponse::Object {
            model: typed.model,
            hidden_params: typed.hidden_params,
            response_ms: None,
        }),
        Some(ResponseView::Realtime { .. }) => Some(CostResponse::Object {
            model: None,
            hidden_params: None,
            response_ms: None,
        }),
        Some(ResponseView::Dictionary(dictionary)) => Some(CostResponse::Dictionary {
            model: dictionary.model,
        }),
        Some(ResponseView::Other) | None => None,
    }
}

fn resolved_target(
    lookup: &CatalogLookup,
    model: String,
    region: Option<String>,
) -> PrefetchTarget {
    match lookup.resolve_model(&model) {
        Ok(resolved) => PrefetchTarget {
            model: resolved.model,
            provider: Some(resolved.provider.slug().to_owned()),
            region,
        },
        Err(failure) => {
            tracing::debug!(?failure, "Error inferring custom_llm_provider");
            PrefetchTarget {
                model,
                provider: None,
                region,
            }
        }
    }
}

fn rebind_response(
    response: Option<&ResponseView<'_>>,
    provider: &mut Option<String>,
    region: &mut Option<String>,
) -> bool {
    match response {
        Some(ResponseView::Typed(typed)) => typed
            .hidden_params
            .is_none_or(|hidden| rebind_typed(hidden, provider, region)),
        Some(ResponseView::Realtime { .. }) => {
            *provider = provider.take().filter(|name| !name.is_empty());
            true
        }
        Some(ResponseView::Dictionary(_) | ResponseView::Other) | None => true,
    }
}

fn rebind_typed(
    hidden: &IndexMap<String, Json>,
    provider: &mut Option<String>,
    region: &mut Option<String>,
) -> bool {
    let previous_provider = provider.take();
    let Rebind::Name(provider_override) =
        hidden_name(previous_provider, hidden, "custom_llm_provider", true)
    else {
        return false;
    };
    *provider = provider_override;
    let previous_region = region.take();
    let Rebind::Name(region_override) = hidden_name(previous_region, hidden, "region_name", false)
    else {
        return false;
    };
    *region = region_override;
    true
}

fn hidden_name(
    current: Option<String>,
    hidden: &IndexMap<String, Json>,
    field: &'static str,
    filter_empty: bool,
) -> Rebind {
    match hidden.get(field) {
        None => {
            let kept = if filter_empty {
                current.filter(|name| !name.is_empty())
            } else {
                current
            };
            Rebind::Name(kept)
        }
        Some(Json::Null) => Rebind::Name(None),
        Some(Json::Text(text)) => Rebind::Name(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => Rebind::Invalid,
    }
}
