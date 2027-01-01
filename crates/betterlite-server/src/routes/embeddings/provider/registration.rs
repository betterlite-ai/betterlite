use betterlite_models::decisions::Json;
use betterlite_router::deployment_catalog::types::LookupRequest;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::router_caches::reads::CatalogView;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::super::wildcard::{Source, WildcardError, candidates};
use crate::app::inference::router_calls::text_executors::failed;
use crate::state::ServerState;

// Different templates, credentials or TLS policies can share a model_info.id.
// Match the parameters the router bound, including the expanded model for a pattern.
pub(in crate::routes::embeddings) fn registered(
    state: &ServerState,
    catalog: CatalogView<'_>,
    lookup: &LookupRequest<'_>,
    id: &str,
    args: &RequestMap,
) -> Result<(DeploymentSpec, Source), GenericError> {
    let rows = catalog.1.models.iter().filter(|row| row.id() == Some(id));
    let shared = rows.clone().nth(1).is_some();
    let matches = |row: &DeploymentSpec| !shared || same_registration(row, args);
    let model = args.get("model");
    let row = rows
        .filter(|row| matches(row))
        .find(|row| {
            !shared || row.model_name.contains('*') || row.litellm_params.get("model") == model
        })
        .ok_or_else(|| failed(400, "selected embedding deployment is no longer available"))?;
    if !row.model_name.contains('*') || lookup.model == row.model_name {
        return Ok((row.clone(), Source::Direct));
    }
    let (_, source) =
        candidates(catalog, lookup, state).map_err(|error| failed(400, &error.to_string()))?;
    let selected = match &source {
        Source::Direct => row.clone(),
        Source::Pattern(pairs) => {
            let pair = pairs.iter().find(|pair| {
                pair.deployment.id() == Some(id)
                    && matches(&pair.deployment)
                    && matches!(model, Some(Json::Text(name)) if name == &pair.model)
            });
            pair.ok_or_else(|| failed(400, &WildcardError::Unregistered.to_string()))?
                .deployment
                .clone()
        }
    };
    Ok((selected, source))
}

fn same_registration(row: &DeploymentSpec, args: &RequestMap) -> bool {
    let keys = [
        "api_key",
        "api_base",
        "ssl_verify",
        "mock_response",
        "order",
    ];
    if let Some(Json::Object(info)) = args.get("model_info")
        && info.get("team_id") != row.model_info.get("team_id")
    {
        return false;
    }
    keys.iter()
        .all(|key| row.litellm_params.get(*key) == args.get(*key))
}
