use std::collections::BTreeMap;

use betterlite_env::{EnvError, number};
use betterlite_models::decisions::Json;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::off_peak::schema::OffPeakBlockEntry;
use betterlite_models::price_lookup::PricedModel;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_models::tiered_pricing::Tier;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::lookup::CatalogLookup;
use crate::cost::call_price::model_names::PrefetchTarget;
use crate::cost::context::{CostResponse, IdentityRequest, ProviderInference, billing_model_name};
use crate::cost::prepare::{CompletionBillingInput, ResponseView};
use crate::cost::special::policy::ModelResolver;
use crate::routes::CallType;

const CACHE_READ_KEY: &str = "cache_read_input_token_cost";

#[derive(Deserialize)]
struct Tables<'raw> {
    #[serde(borrow, default)]
    tiered_pricing: Option<&'raw RawValue>,
    #[serde(borrow, default)]
    off_peak_pricing: Option<&'raw RawValue>,
}

pub(super) fn priced_model(raw: &str) -> Option<PricedModel> {
    let record = serde_json::from_str(raw).ok()?;
    let tables: Tables<'_> = serde_json::from_str(raw).ok()?;
    let tiered_pricing = tables
        .tiered_pricing
        .and_then(|tiers| serde_json::from_str::<Vec<Tier>>(tiers.get()).ok())
        .unwrap_or_default();
    let off_peak_pricing = tables
        .off_peak_pricing
        .and_then(|block| serde_json::from_str::<OffPeakBlockEntry>(block.get()).ok())
        .and_then(|entry| entry.as_block().cloned());
    let off_peak_cache_read_present = tables
        .off_peak_pricing
        .and_then(|block| serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(block.get()).ok())
        .is_some_and(|block| block.contains_key(CACHE_READ_KEY));
    Some(PricedModel {
        record,
        tiered_pricing,
        off_peak_pricing,
        off_peak_cache_read_present,
    })
}

// Together's environment limits are signed, so even a zero-parameter model can skip a negative limit.
#[derive(Debug, PartialEq, Eq)]
pub struct TogetherTiers {
    pub(super) chat: [(i64, &'static str); 6],
    pub(super) embedding: [(i64, &'static str); 2],
}

pub fn together_tiers(environment: &BTreeMap<String, String>) -> Result<TogetherTiers, EnvError> {
    let limit = |name: &str, fallback| {
        let value = environment.get(name).map_or("", String::as_str);
        number::<i64>(name, value).map(|parsed| parsed.unwrap_or(fallback))
    };
    Ok(TogetherTiers {
        chat: [
            (limit("TOGETHER_AI_4_B", 4)?, "together-ai-up-to-4b"),
            (limit("TOGETHER_AI_8_B", 8)?, "together-ai-4.1b-8b"),
            (limit("TOGETHER_AI_21_B", 21)?, "together-ai-8.1b-21b"),
            (limit("TOGETHER_AI_41_B", 41)?, "together-ai-21.1b-41b"),
            (limit("TOGETHER_AI_80_B", 80)?, "together-ai-41.1b-80b"),
            (limit("TOGETHER_AI_110_B", 110)?, "together-ai-81.1b-110b"),
        ],
        embedding: [
            (
                limit("TOGETHER_AI_EMBEDDING_150_M", 150)?,
                "together-ai-embedding-up-to-150m",
            ),
            (
                limit("TOGETHER_AI_EMBEDDING_350_M", 350)?,
                "together-ai-embedding-151m-to-350m",
            ),
        ],
    })
}

impl TogetherTiers {
    pub(crate) fn category(&self, model: &str, call_type: CallType) -> String {
        let (suffix, tiers) = if matches!(call_type, CallType::Embedding | CallType::Aembedding) {
            ('m', self.embedding.as_slice())
        } else {
            ('b', self.chat.as_slice())
        };
        let name = model.to_lowercase();
        let digits = name.match_indices(suffix).find_map(|(end, _)| {
            let prefix = name.get(..end)?;
            let start = prefix
                .trim_end_matches(|digit: char| digit.is_ascii_digit())
                .len();
            prefix.get(start..).filter(|run| !run.is_empty())
        });
        digits
            .and_then(|run| run.parse::<i64>().ok())
            .and_then(|size| tiers.iter().find(|(limit, _)| size <= *limit))
            .map_or(name, |(_, category)| (*category).to_owned())
    }
}

#[must_use]
pub const fn uses_full_cache(call_type: CallType) -> bool {
    matches!(
        call_type,
        CallType::Speech
            | CallType::Aspeech
            | CallType::Rerank
            | CallType::Arerank
            | CallType::Ocr
            | CallType::Aocr
            | CallType::RetrieveBatch
            | CallType::AretrieveBatch
            | CallType::Transcription
            | CallType::Atranscription
    )
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("no provider can be inferred from the model name")]
pub struct NoProvider;

#[derive(Clone, Copy, Debug)]
pub enum MetadataCacheKind {
    Helper,
    Full,
    Tool,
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

const fn response_cost_view<'view>(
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
