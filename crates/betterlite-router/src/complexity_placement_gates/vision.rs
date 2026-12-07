use std::collections::BTreeSet;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use betterlite_prompts::message_content::image::request_contains_image_content;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::scope::all_deployments;
use crate::deployment_identity::spec::DeploymentSpec;

use super::PlacementGates;
use super::error::GateError;

// supports_vision's tri-state: the map declares it, declares it false, or says nothing
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Supported,
    Disabled,
    Unknown,
}

impl From<Option<bool>> for Verdict {
    fn from(declared: Option<bool>) -> Self {
        match declared {
            Some(true) => Self::Supported,
            Some(false) => Self::Disabled,
            None => Self::Unknown,
        }
    }
}

// litellm.supports_vision and is_vision_explicitly_disabled, answered from the model cost map
pub trait VisionLookup: Send + Sync {
    fn verdict(&self, model: &str) -> Verdict;
}

pub struct CatalogVision<'catalog> {
    pub catalog: &'catalog ModelCatalog,
}

impl VisionLookup for CatalogVision<'_> {
    fn verdict(&self, model: &str) -> Verdict {
        let query = ModelQuery {
            model,
            provider: None,
        };
        // the map raises for a name its resolution rejects, which reads as not declared
        let resolved = find_info(self.catalog, &BEDROCK_NAMES, &query)
            .ok()
            .flatten();
        Verdict::from(resolved.and_then(|found| found.capabilities.supports_vision))
    }
}

// _vision_verdicts: a deployment's own declaration wins, otherwise its provider model answers
fn deployment_verdict(
    vision: &dyn VisionLookup,
    deployment: &DeploymentSpec,
    model_name: &str,
) -> Verdict {
    match deployment.model_info.get("supports_vision") {
        None | Some(Json::Null) => vision.verdict(deployment_model(deployment, model_name)),
        Some(declared) => {
            if matches!(declared, Json::Bool(true)) {
                Verdict::Supported
            } else {
                Verdict::Disabled
            }
        }
    }
}

// (litellm_params or {}).get("model") or model_name
fn deployment_model<'deployment>(
    deployment: &'deployment DeploymentSpec,
    model_name: &'deployment str,
) -> &'deployment str {
    if let Some(Json::Text(model)) = deployment.litellm_params.get("model")
        && !model.is_empty()
    {
        return model;
    }
    model_name
}

// the verdicts _vision_verdicts returns for a name: one per deployment, the map answer when none serves it
fn verdicts(
    vision: &dyn VisionLookup,
    deployments: &DeploymentCatalog,
    model_name: &str,
) -> Vec<Verdict> {
    let found = all_deployments(deployments, model_name, None);
    if found.is_empty() {
        return vec![vision.verdict(model_name)];
    }
    found
        .iter()
        .map(|deployment| deployment_verdict(vision, deployment, model_name))
        .collect()
}

fn every_verdict(
    vision: &dyn VisionLookup,
    deployments: &DeploymentCatalog,
    model_name: &str,
    accept: fn(Verdict) -> bool,
) -> bool {
    verdicts(vision, deployments, model_name)
        .iter()
        .all(|verdict| accept(*verdict))
}

// _model_accepts_image_input: only an explicit false rules a group out, since the router picks inside it
pub(crate) fn model_accepts_image_input(
    vision: &dyn VisionLookup,
    deployments: &DeploymentCatalog,
    model_name: &str,
) -> bool {
    let found = verdicts(vision, deployments, model_name);
    found
        .into_iter()
        .all(|verdict| matches!(verdict, Verdict::Supported | Verdict::Unknown))
}

// _model_declares_vision_support: every deployment serving the name is declared capable, B330's classifier reading
#[must_use]
pub fn model_declares_vision_support(
    vision: &dyn VisionLookup,
    deployments: &DeploymentCatalog,
    model_name: &str,
) -> bool {
    every_verdict(vision, deployments, model_name, |verdict| {
        verdict == Verdict::Supported
    })
}

// _modality_eligible_models: every pool entry the map or a deployment lets carry an image, plus the default
pub(crate) fn eligible_models(gates: &PlacementGates<'_>) -> BTreeSet<String> {
    let mut names: Vec<&str> = Vec::new();
    for pool in gates.placement.tiers.pools.values() {
        for entry in pool.models() {
            names.push(entry.model_name.as_str());
        }
    }
    if let Some(default) = gates
        .placement
        .default_model
        .filter(|default| !default.is_empty())
    {
        names.push(default);
    }
    names
        .into_iter()
        .filter(|name| model_accepts_image_input(gates.vision, gates.deployments, name))
        .map(str::to_owned)
        .collect()
}

// request_contains_image_content over the resolved messages, which the gate's callers hold as wire messages
pub(crate) fn request_has_image(messages: &[ChatMessage]) -> Result<bool, GateError> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        let value = serde_json::to_value(message)?;
        converted.push(serde_json::from_value::<Message>(value)?);
    }
    Ok(request_contains_image_content(&converted))
}
