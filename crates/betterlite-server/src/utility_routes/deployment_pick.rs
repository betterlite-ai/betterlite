use std::sync::PoisonError;

use betterlite_config::types::{Config, ModelDeployment};
use betterlite_router::model_catalog_lookup::alias::{AliasTarget, from_config};
use betterlite_router::simple_shuffle::{Candidate, pick};
use rand::rngs::StdRng;

use crate::state::ServerState;

pub struct Picked<'config> {
    pub deployment: &'config ModelDeployment,
    // the position in model_list, which provider_resolution.deployments is indexed by
    pub index: usize,
    // LiteLLM's litellm_model_name after the prefix cut, or None when the router answers no deployment
    pub litellm_model_name: Option<String>,
}

// llm_router.async_get_available_deployment: one deployment for the group, aliases resolved one step,
// weighted like LiteLLM; any failure logs and leaves the request unrouted
pub fn pick_deployment<'state>(state: &'state ServerState, model: &str) -> Option<Picked<'state>> {
    let config = &state.config;
    let group = resolve_group(config, model);
    let candidates: Vec<(usize, &ModelDeployment)> = config
        .model_list
        .iter()
        .enumerate()
        .filter(|(_index, deployment)| deployment.model_name == group)
        .collect();
    if candidates.is_empty() {
        tracing::info!(model, "no deployment matched the model group");
        return None;
    }
    let weights: Vec<Candidate> = candidates
        .iter()
        .map(|(_index, deployment)| Candidate {
            weight: deployment.litellm_params.weight.unwrap_or_default(),
            rpm: deployment.litellm_params.rpm.unwrap_or_default(),
            tpm: deployment.litellm_params.tpm.unwrap_or_default(),
        })
        .collect();
    let selected = {
        let mut random: std::sync::MutexGuard<'_, StdRng> = state
            .executor
            .random
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pick(&weights, &mut *random)
    };
    let position = match selected {
        Ok(position) => position,
        Err(error) => {
            tracing::warn!(model, error = %error, "no deployment could be picked");
            return None;
        }
    };
    let (index, deployment) = *candidates.get(position)?;
    let full = deployment.litellm_params.model.clone().unwrap_or_default();
    let cut = full
        .split_once('/')
        .map_or_else(|| full.as_str(), |(_provider, rest)| rest);
    let litellm_model_name = (!cut.is_empty()).then(|| cut.to_owned());
    Some(Picked {
        deployment,
        index,
        litellm_model_name,
    })
}

// model_group_alias answers the group a name stands for, as LiteLLM's router does before listing
pub fn resolve_group<'config>(config: &'config Config, model: &str) -> &'config str {
    let aliases = from_config(&config.sections.deployment_catalog.model_group_alias);
    match aliases.get(model).and_then(AliasTarget::resolved) {
        Some(target) => target,
        None => model,
    }
}
