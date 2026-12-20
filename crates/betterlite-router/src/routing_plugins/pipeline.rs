use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::deployment_identity::spec::DeploymentSpec;

use super::error::RoutingPluginError;
use super::{PluginMessages, RoutingContext, RoutingPlugin, parse_plugin_context};

pub const SIGNALS_KEY: &str = "routing_plugin_signals";
pub const CANDIDATES_KEY: &str = "_routing_plugin_candidate_models";

// each plugin's reply replaces the context the next one reads, in config order
pub async fn run_plugins(
    plugins: &[Arc<dyn RoutingPlugin>],
    context: RoutingContext,
) -> Result<RoutingContext, RoutingPluginError> {
    let mut current = context;
    for (index, plugin) in plugins.iter().enumerate() {
        let reply = plugin
            .run(&current)
            .await
            .map_err(|source| RoutingPluginError::Plugin { index, source })?;
        current = parse_plugin_context(&reply)?;
    }
    Ok(current)
}

// Router._run_routing_plugins: the request metadata keeps the signals, and the candidates only when a plugin narrowed them
pub async fn run_routing_plugins(
    plugins: &[Arc<dyn RoutingPlugin>],
    candidate_models: Vec<String>,
    messages: PluginMessages,
    metadata: &mut JsonObject,
) -> Result<RoutingContext, RoutingPluginError> {
    let offered = candidate_models.len();
    let context = RoutingContext {
        raw_messages: messages.raw_messages,
        structured_messages: messages.structured_messages,
        candidate_models,
        metadata: metadata.clone(),
        signals: JsonObject::new(),
    };
    let finished = run_plugins(plugins, context).await?;
    metadata.insert(
        SIGNALS_KEY.to_owned(),
        Json::Object(finished.signals.clone()),
    );
    if finished.candidate_models.len() < offered {
        let kept = finished
            .candidate_models
            .iter()
            .cloned()
            .map(Json::Text)
            .collect();
        metadata.insert(CANDIDATES_KEY.to_owned(), Json::List(kept));
    }
    Ok(finished)
}

// Router._filter_by_routing_plugin_candidates: only deployments whose litellm_params.model a plugin kept
#[must_use]
pub fn filter_by_candidates(
    deployments: Vec<DeploymentSpec>,
    candidates: &[String],
) -> Vec<DeploymentSpec> {
    deployments
        .into_iter()
        .filter(|deployment| {
            matches!(
                deployment.litellm_params.get("model"),
                Some(Json::Text(model)) if candidates.contains(model)
            )
        })
        .collect()
}
