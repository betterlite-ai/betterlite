use crate::cost::completion::resolver::together_category;
use betterlite_config::sections::full_model_metadata::TogetherLimits;
use betterlite_logging::fields::usage::Usage;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::provider_model_sets::{ProviderModelSet, ProviderModelSets};
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::together_ai_cost::{CostMap, model_has_registry_pricing};

use super::error::CallPriceError;
use super::{CallPriceEnv, CallPriceInput};
use crate::cost::completion::args::CompletionArgs;
use crate::cost::context::pricing::{PricingQuery, deployment_info};
use crate::cost::image_dispatch::policy::ImageResponseView;
use crate::cost::prepare::ResponseView;
use crate::cost::usage::{BillingResponse, BillingUsage, ResponseKind, get_usage_object};
use crate::routes::CallType;

// The names a call is priced under; this is not the response-model selection of B1682.
pub struct ModelNames {
    pub provider: String,
    // The catalog key the raw lookup picked, else the model as given.
    pub model: String,
    // The model with its first slash component removed, kept for speech, transcription and Vertex.
    pub without_prefix: String,
}

const MAX_REPOSITORY_SEGMENTS: usize = 8;
const MAX_REPOSITORY_SEGMENT_BYTES: usize = 128;
pub(crate) fn bounded_repo_path(model: &str) -> bool {
    model.split('/').enumerate().all(|(index, segment)| {
        index < MAX_REPOSITORY_SEGMENTS
            && !segment.is_empty()
            && segment.len() <= MAX_REPOSITORY_SEGMENT_BYTES
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    })
}
// The model after repeated leading `provider/` chains collapse to one.
fn collapse<'name>(model: &'name str, prefix: &str) -> &'name str {
    let mut current = model;
    while let Some(remainder) = current.strip_prefix(prefix)
        && remainder.starts_with(prefix)
    {
        current = remainder;
    }
    current
}

pub fn select(
    model: &str,
    input: &CallPriceInput<'_>,
    env: &CallPriceEnv<'_>,
) -> Result<ModelNames, CallPriceError> {
    names_for(
        model,
        input.custom_llm_provider,
        input.region_name,
        env.lookup,
        env.resolution,
    )
}
pub fn names_for(
    model: &str,
    custom_llm_provider: Option<&str>,
    region_name: Option<&str>,
    lookup: &dyn PriceLookup,
    resolution: &ResolutionContext<'_>,
) -> Result<ModelNames, CallPriceError> {
    let mut current = model;
    let provider;
    let mut joined = model.to_owned();
    if let Some(supplied) = custom_llm_provider {
        let prefix = format!("{supplied}/");
        current = collapse(model, &prefix);
        let bare = current.strip_prefix(prefix.as_str());
        joined = bare.map_or_else(|| format!("{prefix}{current}"), |_| current.to_owned());
        if let Some(region) = region_name {
            let regional = format!("{prefix}{region}/{}", bare.unwrap_or(current));
            if lookup.raw_cost_map_entry(&regional).is_some() {
                joined = regional;
            }
        }
        provider = supplied.to_owned();
    } else {
        let resolved = resolve(
            &ResolutionRequest {
                model,
                custom_llm_provider: None,
                api_base: None,
                api_key: None,
            },
            resolution,
        )
        .map_err(|source| CallPriceError::Resolution { source })?;
        provider = resolved.provider.slug().to_owned();
    }
    let without_prefix = current.split_once('/').map_or(current, |(_, rest)| rest);
    let chosen = [joined.as_str(), current, without_prefix]
        .into_iter()
        .find(|name| lookup.raw_cost_map_entry(name).is_some())
        .unwrap_or(current);
    Ok(ModelNames {
        provider,
        model: chosen.to_owned(),
        without_prefix: without_prefix.to_owned(),
    })
}
// What a metadata prefetch resolves to before it picks the metadata key.
pub struct PrefetchTarget {
    pub model: String,
    pub provider: Option<String>,
    pub region: Option<String>,
    pub selected_model: Option<String>,
}
// Ports completion_cost's search, Together category and unmapped Replicate decisions before metadata is fetched.
pub fn select_prefetch_target(
    lookup: &dyn PriceLookup,
    replicate_models: &ProviderModelSets,
    mut target: PrefetchTarget,
    call_type: CallType,
    tiers: &TogetherLimits,
) -> Option<PrefetchTarget> {
    if matches!(call_type, CallType::Search | CallType::Asearch) {
        target.model = search_model(&target);
        return Some(target);
    }
    if selects_together_category(lookup, &target) {
        target.model = together_category(tiers, &target.model, call_type);
        return Some(target);
    }
    if unmapped_replicate(lookup, replicate_models, &target.model) {
        return None;
    }
    Some(target)
}
fn search_model(target: &PrefetchTarget) -> String {
    let provider = target.provider.as_deref().unwrap_or_default();
    if provider.is_empty() || target.model.contains('/') {
        return target.model.clone();
    }
    format!("{provider}/search")
}
fn selects_together_category(lookup: &dyn PriceLookup, target: &PrefetchTarget) -> bool {
    let named = target.model.contains("togethercomputer")
        || target.model.contains("together_ai")
        || target.provider.as_deref() == Some("together_ai");
    named && !model_has_registry_pricing(&target.model, &RegistryCostMap { lookup })
}
fn unmapped_replicate(
    lookup: &dyn PriceLookup,
    replicate_models: &ProviderModelSets,
    model: &str,
) -> bool {
    let listed = replicate_models
        .sets
        .get(&ProviderModelSet::Replicate)
        .is_some_and(|models| models.contains(model));
    (listed || model.contains("replicate")) && lookup.raw_cost_map_entry(model).is_none()
}
struct RegistryCostMap<'lookup> {
    lookup: &'lookup dyn PriceLookup,
}
impl CostMap for RegistryCostMap<'_> {
    fn has_price_entry(&self, key: &str) -> bool {
        self.lookup
            .raw_cost_map_entry(key)
            .is_some_and(|entry| entry.contains_key("input_cost_per_token"))
    }
}
// The video call types whose metadata pricing needs are decided by duration and reported cost.
#[must_use]
pub const fn is_video_call(call_type: CallType) -> bool {
    matches!(
        call_type,
        CallType::CreateVideo
            | CallType::AcreateVideo
            | CallType::VideoEdit
            | CallType::AvideoEdit
            | CallType::VideoRemix
            | CallType::AvideoRemix
    )
}
// Video pricing downloads metadata only when duration pricing needs it: no deployment table and no reported cost.
#[must_use]
pub fn video_fetches_metadata(lookup: &dyn PriceLookup, args: &CompletionArgs<'_>) -> bool {
    let Some(usage) = args.charge.response.video_usage.as_ref() else {
        return false;
    };
    if usage.duration_seconds.is_none() || usage.provider_reported_cost_usd.is_some() {
        return false;
    }
    let query = PricingQuery {
        custom_pricing: args.billing.custom_pricing,
        router_model_id: args.billing.router_model_id,
        logging_params: args.charge.logging.params,
    };
    matches!(deployment_info(&query, lookup), Ok(None))
}
// Logged charges compute a token-type breakdown only when the normalized cost usage exists.
#[must_use]
pub fn normalized_usage(args: &CompletionArgs<'_>) -> Option<Usage> {
    let (kind, supplied) = match args.billing.response {
        Some(ResponseView::Typed(typed)) => (typed.kind, &typed.usage),
        Some(ResponseView::Dictionary(dictionary)) => (ResponseKind::Other, &dictionary.usage),
        Some(ResponseView::Realtime { usage, .. }) => return Some((*usage).clone()),
        Some(ResponseView::Other) | None => return None,
    };
    let usage = match supplied {
        BillingUsage::Absent | BillingUsage::Null => return None,
        BillingUsage::Chat(found) => BillingUsage::Chat(found),
        BillingUsage::Response(found) => BillingUsage::Response(found),
        BillingUsage::Transcription(found) => BillingUsage::Transcription(found),
        BillingUsage::DecisionsIr(found) => BillingUsage::DecisionsIr(found),
        BillingUsage::DecisionsOpenAi(found) => BillingUsage::DecisionsOpenAi(found),
        BillingUsage::Interactions(found) => BillingUsage::Interactions(found),
        BillingUsage::Mapping(found) => BillingUsage::Mapping(found),
        BillingUsage::TypedRecord(found) => BillingUsage::TypedRecord(found),
    };
    let billing = BillingResponse {
        kind,
        usage,
        service_tier: None,
        hidden_params: None,
    };
    get_usage_object(&billing).ok().flatten()
}
// Ports completion_cost branches that return before get_token_type_cost_breakdown runs.
#[must_use]
pub fn ends_before_breakdown(args: &CompletionArgs<'_>, call_type: CallType) -> bool {
    if is_video_call(call_type)
        || matches!(
            call_type,
            CallType::SendMessage
                | CallType::AsendMessage
                | CallType::CallMcpTool
                | CallType::Search
                | CallType::Asearch
                | CallType::VectorStoreSearch
                | CallType::AvectorStoreSearch
        )
    {
        return true;
    }
    if is_image_response(args, call_type) {
        return true;
    }
    call_type == CallType::PrivateArealtime
        && matches!(args.billing.response, Some(ResponseView::Realtime { .. }))
}
#[must_use]
pub const fn is_image_response(args: &CompletionArgs<'_>, call_type: CallType) -> bool {
    let image_call = args.charge.passthrough_image
        || matches!(
            call_type,
            CallType::ImageGeneration
                | CallType::AimageGeneration
                | CallType::ImageEdit
                | CallType::AimageEdit
        );
    image_call
        && matches!(
            args.charge.response.image.response,
            ImageResponseView::Image(_)
        )
}
pub(crate) fn inferred_hf(
    model: &str,
    provider: Option<&str>,
    resolution: &ResolutionContext<'_>,
) -> bool {
    provider == Some("huggingface")
        || (provider.is_none()
            && inferred_provider(model, resolution)
                .is_some_and(|identity| identity.slug() == "huggingface"))
}
