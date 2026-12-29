use betterlite_config::sections::full_model_metadata::TogetherLimits;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::off_peak::schema::OffPeakBlockEntry;
use betterlite_models::price_lookup::PricedModel;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_models::tiered_pricing::Tier;
use num_traits::ToPrimitive as _;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::BTreeMap;

use super::lookup::{CatalogLookup, LoadedLookup};
use crate::cost::call_price::model_names::PrefetchTarget;
use crate::cost::context::{IdentityRequest, ProviderInference, billing_model_name};
use crate::cost::prepare::{
    AttemptOutcome, BillingTokenCounter, CompletionBillingInput, PreparedCompletion, ResponseView,
    prepare,
};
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
const CHAT: [&str; 6] = [
    "together-ai-up-to-4b",
    "together-ai-4.1b-8b",
    "together-ai-8.1b-21b",
    "together-ai-21.1b-41b",
    "together-ai-41.1b-80b",
    "together-ai-81.1b-110b",
];
const EMBEDDING: [&str; 2] = [
    "together-ai-embedding-up-to-150m",
    "together-ai-embedding-151m-to-350m",
];
pub(crate) fn together_category(tiers: &TogetherLimits, model: &str, kind: CallType) -> String {
    let (suffix, limits, labels) = if matches!(kind, CallType::Embedding | CallType::Aembedding) {
        ('m', tiers.embedding.as_slice(), EMBEDDING.as_slice())
    } else {
        ('b', tiers.chat.as_slice(), CHAT.as_slice())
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
        .and_then(|run| run.parse::<f64>().ok()?.to_i64())
        .and_then(|size| limits.iter().position(|limit| size <= *limit))
        .and_then(|index| labels.get(index))
        .map_or(name, |label| (*label).to_owned())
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
impl<Client: ModelInfoClient> ModelResolver for LoadedLookup<'_, Client> {
    type Failure = ResolutionError;

    fn resolve_model(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(&request, &self.lookup.resolution(&self.snapshot))
    }
}

impl<Client: ModelInfoClient> ProviderInference for LoadedLookup<'_, Client> {
    type Failure = NoProvider;

    fn inferred_provider(&self, model: &str) -> Result<ProviderIdentity, NoProvider> {
        inferred_provider(model, &self.lookup.resolution(&self.snapshot)).ok_or(NoProvider)
    }
}

fn request_model(
    lookup: &LoadedLookup<'_>,
    billing: &CompletionBillingInput<'_>,
) -> Option<String> {
    let identity = IdentityRequest {
        model: billing.model,
        response: None,
        base_model: billing.base_model,
        custom_pricing: billing.custom_pricing,
        custom_llm_provider: billing.custom_llm_provider,
        router_model_id: billing.router_model_id,
        region_name: billing.region_name,
    };
    billing_model_name(&identity, lookup, lookup)
}
// Preparing a bare prompt here would invoke the endpoint's token counter twice.
pub async fn prefetch_target(
    lookup: &LoadedLookup<'_>,
    billing: &CompletionBillingInput<'_>,
    counter: &dyn BillingTokenCounter,
) -> Option<PrefetchTarget> {
    // A response can name a model even when the call has no billing target.
    billing.model?;
    let from_request = || {
        let model = request_model(lookup, billing)?;
        let target = PrefetchTarget {
            selected_model: Some(model.clone()),
            model,
            provider: billing.custom_llm_provider.map(str::to_owned),
            region: billing.region_name.map(str::to_owned),
        };
        resolved_target(lookup, billing, target)
    };
    if matches!(billing.response, None | Some(ResponseView::Other)) {
        return from_request();
    }
    match prepare(billing, lookup, lookup, counter).await.ok()? {
        PreparedCompletion::WebsocketPartitions(_) => from_request(),
        PreparedCompletion::Attempts(attempts) => {
            let selected = attempts.selected_model;
            attempts
                .attempts
                .into_iter()
                .filter_map(|attempt| {
                    if !matches!(attempt.outcome, AttemptOutcome::Ready(_)) {
                        return None;
                    }
                    Some(PrefetchTarget {
                        model: attempt.model?,
                        provider: attempt.custom_llm_provider,
                        region: attempt.region_name,
                        selected_model: selected.clone(),
                    })
                })
                .find_map(|target| resolved_target(lookup, billing, target))
        }
    }
}
fn resolved_target(
    lookup: &LoadedLookup<'_>,
    billing: &CompletionBillingInput<'_>,
    mut target: PrefetchTarget,
) -> Option<PrefetchTarget> {
    if target.provider.is_none() {
        let resolved = lookup.resolve_model(&target.model).ok()?;
        target.model = resolved.model;
        target.provider = Some(resolved.provider.slug().to_owned());
    }
    if billing.custom_pricing == Some(true) || billing.base_model.is_some() {
        target.region = None;
    }
    Some(target)
}

impl<Client: ModelInfoClient> ModelResolver for CatalogLookup<Client> {
    type Failure = ResolutionError;

    fn resolve_model(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        self.load().resolve_model(model)
    }
}

impl<Client: ModelInfoClient> ProviderInference for CatalogLookup<Client> {
    type Failure = NoProvider;

    fn inferred_provider(&self, model: &str) -> Result<ProviderIdentity, NoProvider> {
        self.load().inferred_provider(model)
    }
}
