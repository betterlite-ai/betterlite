use std::collections::BTreeSet;
use std::ptr;

use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_auth::source_auth::source_identity;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::routing::simple_shuffle::pick_matching;
use crate::state::ServerState;

use super::deployment::merge_deployment;

#[rustfmt::skip]
pub(in crate::api::vector_search_routes::processing) fn route_model(server: &ServerState, catalog: Option<&ProxyRouter>, key: &UserAPIKeyAuth, data: &mut Object) -> Result<Option<usize>, ProviderFailure> {
    let model = match data.get("model") {
        Some(JsonValue::String(model)) if !model.is_empty() => model.clone(),
        None | Some(JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) | JsonValue::String(_)) => return Ok(None),
    };
    let unknown = || ProviderFailure::deployment(Some(&model));
    let catalog_router = catalog.ok_or_else(unknown)?;
    let index = select_deployment_index(server, catalog_router, key, &model)?;
    merge_deployment(server, index, data)?;
    Ok(Some(index))
}

fn select_deployment_index(
    server: &ServerState,
    catalog_router: &ProxyRouter,
    key: &UserAPIKeyAuth,
    model: &str,
) -> Result<usize, ProviderFailure> {
    let unknown = || ProviderFailure::deployment(Some(model));
    let snapshot = catalog_router.catalog_snapshot();
    let rows = candidate_rows(server, catalog_router, &snapshot, key, model)?;
    let matching = matching_deployments(server, &snapshot, &rows);
    let deployment = pick_matching(
        &server.executor,
        model,
        &matching,
        "a model group or deployment model",
    )
    .map_err(|_error| unknown())?;
    server
        .executor
        .deployments
        .iter()
        .position(|candidate| ptr::addr_eq(candidate, deployment))
        .ok_or_else(unknown)
}

#[rustfmt::skip]
fn candidate_rows(server: &ServerState, catalog_router: &ProxyRouter, snapshot: &DeploymentCatalog, key: &UserAPIKeyAuth, model: &str) -> Result<Vec<DeploymentSpec>, ProviderFailure> {
    let unknown = || ProviderFailure::deployment(Some(model));
    let queries = catalog_router.catalog_queries(snapshot);
    let admin = user_api_key_has_admin_view(key);
    let team_id = if admin { None } else { source_identity(key).team_id.filter(|team| !team.is_empty()) };
    let mapped = server.config.sections.pre_call.model_alias_map.get(model).map_or(model, String::as_str);
    let mut rows = if let Some(row) = queries.lookup.get_deployment(mapped).map_err(|_error| unknown())? {
        if !admin && model_info_text(&row.model_info, "team_id").is_some_and(|owner| team_id != Some(owner)) {
            return Err(unknown());
        }
        vec![row.clone()]
    } else {
        queries.lookup.get_model_list(Some(mapped), team_id).map_err(|_error| unknown())?
    };
    append_fallback_rows(&mut rows, snapshot, mapped, team_id, admin);
    Ok(rows)
}

#[rustfmt::skip]
fn append_fallback_rows(rows: &mut Vec<DeploymentSpec>, snapshot: &DeploymentCatalog, mapped: &str, team_id: Option<&str>, admin: bool) {
    if rows.is_empty() {
        rows.extend(snapshot.models.iter().filter(|row| {
            litellm_model(row) == mapped && (admin || model_info_text(&row.model_info, "team_id").is_none_or(|owner| team_id == Some(owner)))
        }).cloned());
    }
    rows.extend(snapshot.models.iter().filter(|row| {
        model_info_text(&row.model_info, "team_public_model_name") == Some(mapped) && (admin || model_info_text(&row.model_info, "team_id").is_none_or(|owner| team_id == Some(owner)))
    }).cloned());
}

fn matching_deployments<'deployment>(
    server: &'deployment ServerState,
    snapshot: &DeploymentCatalog,
    rows: &[DeploymentSpec],
) -> Vec<&'deployment ChatDeployment> {
    let mut seen = BTreeSet::new();
    rows.iter()
        .filter_map(|row| {
            let id = row.id()?;
            if !seen.insert(id.to_owned()) {
                return None;
            }
            let position = snapshot
                .models
                .iter()
                .position(|entry| entry.id() == Some(id))?;
            server.executor.deployments.get(position)
        })
        .collect()
}

fn model_info_text<'info>(model_info: &'info JsonObject, field: &str) -> Option<&'info str> {
    match model_info.get(field) {
        Some(Json::Text(value)) => Some(value),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
