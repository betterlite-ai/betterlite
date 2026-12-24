use std::sync::Arc;

use betterlite_models::model_registration::JsonObject;
use rand::Rng;

use crate::complexity_placement::pools::{model_names, pick_from_names};
use crate::tier_definitions::model::TierSet;

use super::error::RoutingPluginError;
use super::pipeline::run_plugins;
use super::{PluginMessages, RoutingContext, RoutingPlugin};

pub struct TierRequest<'request> {
    pub tiers: &'request TierSet,
    pub tier_key: &'request str,
    pub allowed_models: Option<&'request [String]>,
    pub messages: PluginMessages,
    pub metadata: JsonObject,
}

// ComplexityRouter._pick_model_for_tier with plugins: they narrow the tier's pool, and an empty answer is a policy result
pub async fn pick_with_plugins<R>(
    plugins: &[Arc<dyn RoutingPlugin>],
    request: TierRequest<'_>,
    random: &mut R,
) -> Result<String, RoutingPluginError>
where
    R: Rng + Send,
{
    let full_pool = request
        .tiers
        .pools
        .get(request.tier_key)
        .map_or_else(Vec::new, model_names);
    let pool: Vec<String> = match request.allowed_models {
        Some(allowed) => full_pool
            .into_iter()
            .filter(|model| allowed.contains(model))
            .collect(),
        None => full_pool,
    };
    if pool.is_empty() {
        return Err(RoutingPluginError::NoModelsForTier {
            tier: request.tier_key.to_owned(),
        });
    }
    let context = RoutingContext {
        raw_messages: request.messages.raw_messages,
        structured_messages: request.messages.structured_messages,
        candidate_models: pool,
        metadata: request.metadata,
        signals: JsonObject::new(),
    };
    let finished = run_plugins(plugins, context).await?;
    if finished.candidate_models.is_empty() {
        return Err(RoutingPluginError::NoCandidatesLeft {
            tier: request.tier_key.to_owned(),
        });
    }
    Ok(pick_from_names(
        &finished.candidate_models,
        request.tier_key,
        random,
    )?)
}
