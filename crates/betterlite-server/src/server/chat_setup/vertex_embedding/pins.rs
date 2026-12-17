use std::collections::BTreeMap;

use betterlite_config::sections::vertex_embedding_dispatch::Settings as EmbeddingSettings;
use betterlite_core::vertex_embedding_dispatch::{Pinned, pin};
use betterlite_models::decisions::Extra;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};

use super::VertexEmbeddingSetupError;

// The core pins plus the raw litellm_params they were read from, for the values the core pin drops.
pub(crate) struct DeploymentPins {
    pub(crate) pins: Pinned,
    pub(crate) params: Extra,
}

pub(crate) fn pinned_deployments(
    deployments: &[ChatDeployment],
    embedding: &EmbeddingSettings,
) -> Result<BTreeMap<String, DeploymentPins>, VertexEmbeddingSetupError> {
    let mut pinned = BTreeMap::new();
    for (deployment, params) in deployments.iter().zip(&embedding.deployments) {
        let DeploymentProvider::Unsupported { model } = &deployment.provider else {
            continue;
        };
        if !(model.starts_with("vertex_ai/") || model.starts_with("vertex_ai_beta/")) {
            continue;
        }
        let pins = pin(&params.0).map_err(|source| VertexEmbeddingSetupError::Pinned {
            model_name: deployment.model_group.clone(),
            source,
        })?;
        pinned.insert(
            deployment.model_id.clone(),
            DeploymentPins {
                pins,
                params: params.0.clone(),
            },
        );
    }
    Ok(pinned)
}
