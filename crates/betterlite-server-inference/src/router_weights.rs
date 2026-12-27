use betterlite_config::sections::router_weights::Weights;
use betterlite_models::decisions::Json;
use betterlite_server_management::router_weight_references::weights::{
    RouterWeightsError, decode_router_weights,
};

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum Invalid {
    #[error("router settings exceed one MiB")]
    TooLarge,
    #[error("router settings must be JSON")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Settings(#[from] RouterWeightsError),
}

pub fn decode(settings: &Json) -> Result<Option<Weights>, RouterWeightsError> {
    let Some(groups) = decode_router_weights(settings)? else {
        return Ok(None);
    };
    let mut weights = Weights::new();
    for (name, members) in groups {
        let group = members
            .into_iter()
            .map(|(id, weight)| (id.0, weight.0))
            .collect();
        weights.insert(name.0, group);
    }
    Ok(Some(weights))
}
