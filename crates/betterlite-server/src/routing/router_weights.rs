use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_context_sources::router_settings::{
    MAX_ROUTER_SETTINGS_BYTES, hierarchical_router_settings, parse_router_settings_value,
};
use betterlite_config::sections::router_weights::{Group, Weights};
use betterlite_config::types::Config;
use betterlite_core::api::request_intake::controls::UNTRUSTED_ROOT_CONTROL_FIELDS;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::request::ROUTER_SETTINGS_OVERRIDE_FIELD;
use betterlite_router::simple_shuffle::Candidate;
use betterlite_router::simple_shuffle::scoped::select;
use betterlite_server_inference::router_weights::{Invalid, decode};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::api::request_intake::IntakeCaller;
use crate::app::spend::cli_writer_store;
use crate::cost_estimate_route::deployments::{DeploymentSet, DeploymentSetError};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

mod tests;

pub fn parse(body: &[u8]) -> Result<Option<Weights>, Invalid> {
    if body.len() > MAX_ROUTER_SETTINGS_BYTES {
        return Err(Invalid::TooLarge);
    }
    let settings = serde_json::from_slice(body)?;
    Ok(decode(&settings)?)
}

#[derive(Deserialize)]
struct RawSettings {
    router_settings: Option<Box<RawValue>>,
}

// The request bodies the key and team writes read, so the byte bound applies before their router_settings decode.
pub fn parse_request_settings(body: &[u8]) -> Result<(), Invalid> {
    let Ok(request) = serde_json::from_slice::<RawSettings>(body) else {
        return Ok(());
    };
    let Some(settings) = request.router_settings else {
        return Ok(());
    };
    match parse(settings.get().as_bytes()) {
        Err(Invalid::TooLarge) => Err(Invalid::TooLarge),
        Ok(_) | Err(Invalid::Json(_) | Invalid::Settings(_)) => Ok(()),
    }
}

// LiteLLM strips the untrusted root controls in pre-call and pops the proxy-only router override before dispatch.
pub(crate) fn strip_untrusted_root_controls<V>(passthrough: &mut IndexMap<String, V>) {
    for name in UNTRUSTED_ROOT_CONTROL_FIELDS {
        passthrough.shift_remove(name);
    }
    passthrough.shift_remove(ROUTER_SETTINGS_OVERRIDE_FIELD);
}

#[derive(Default, Deserialize)]
struct Key {
    router_settings: Option<Json>,
    team_id: Option<String>,
}

async fn saved(caller: &IntakeCaller, key: &Key) -> Option<JsonObject> {
    let settings = key.router_settings.as_ref();
    if let (Some(team), Some(state), Some(tasks)) = (&key.team_id, &caller.server, &caller.tasks)
        && let Some(ports) =
            state
                .virtual_key_auth
                .central_ports
                .install(state, || cli_writer_store(state), tasks)
    {
        return hierarchical_router_settings(settings, Some(team), ports.team_lookup.as_ref())
            .await;
    }
    parse_router_settings_value(settings)
}

pub(crate) struct Scope {
    model: String,
    weights: Group,
}

pub(crate) async fn scope(caller: &IntakeCaller, model: Option<&str>) -> Arc<Scope> {
    let key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref())
        .and_then(|source| {
            serde_json::to_value(source)
                .and_then(serde_json::from_value::<Key>)
                .inspect_err(|error| tracing::warn!(%error, "cannot read saved router settings"))
                .ok()
        })
        .unwrap_or_default();
    let settings = saved(caller, &key).await;
    let config = caller.server.as_ref().map(|state| &state.config);
    let name = model.unwrap_or("None");
    Arc::new(resolve(name, config, settings, key.team_id.as_deref()))
}

fn resolve(
    name: &str,
    config: Option<&Config>,
    settings: Option<JsonObject>,
    team: Option<&str>,
) -> Scope {
    let sections = config.map(|loaded| &loaded.sections);
    let model = sections
        .and_then(|all| all.deployment_catalog.model_group_alias.get(name))
        .filter(|alias| !alias.model.is_empty())
        .map_or(name, |alias| alias.model.as_str());
    let weights = settings.and_then(|object| {
        let mut groups = decode(&Json::Object(object))
            .inspect_err(|error| tracing::warn!(%error, "ignoring invalid saved router weights"))
            .ok()
            .flatten()?;
        groups.remove(model)
    });
    let internal = team.zip(config).and_then(|(owner, loaded)| {
        let info = &loaded.sections.model_info_v1.deployments;
        let mut rows = loaded.model_list.iter().zip(info);
        rows.find(|(_, row)| {
            row.team_id.as_deref() == Some(owner)
                && row.team_public_model_name.as_deref() == Some(model)
        })
        .map(|(entry, _)| entry.model_name.as_str())
    });
    Scope {
        model: internal.unwrap_or(model).to_owned(),
        weights: weights.unwrap_or_default(),
    }
}

impl Scope {
    pub(crate) fn pick<'executor>(
        &self,
        executor: &'executor ChatExecutor,
    ) -> Result<&'executor ChatDeployment, ChatError> {
        if self.weights.is_empty() {
            return pick_deployment(executor, &self.model);
        }
        let matching: Vec<_> = executor
            .deployments
            .iter()
            .filter(|row| row.model_group == self.model)
            .collect();
        let candidates: Vec<_> = matching
            .iter()
            .map(|row| {
                let metrics = Candidate {
                    weight: row.weight,
                    rpm: row.rpm,
                    tpm: row.tpm,
                };
                (row.model_id.as_str(), metrics)
            })
            .collect();
        let rng = &executor.random;
        let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
        let unknown = || ChatError::UnknownModel {
            model: self.model.clone(),
        };
        let index = select(&candidates, &self.weights, &mut *random).map_err(|_error| unknown())?;
        drop(random);
        let deployment = matching.get(index).copied().ok_or_else(unknown)?;
        let model_id = &deployment.model_id;
        tracing::info!(model = self.model, model_id, "selected deployment");
        Ok(deployment)
    }
}

pub(crate) fn deployments(state: &ServerState) -> Result<DeploymentSet, DeploymentSetError> {
    let config = &state.config;
    let mut set = DeploymentSet::from_config(config)?;
    let router = &state.virtual_key_auth.central_ports.router;
    let installed = router
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(view) = installed.and_then(|views| views.current()) {
        set.catalog.clone_from(&view.router.catalog_snapshot());
        return Ok(set);
    }
    let entries = &config.sections.model_info_v1.deployments;
    let catalog = &mut set.catalog;
    catalog.id_index.clear();
    let models = catalog.models.iter_mut().zip(&state.executor.deployments);
    for (index, ((row, chat), info)) in models.zip(entries).enumerate() {
        let id = &chat.model_id;
        catalog.id_index.insert(id.clone(), index);
        let public = info.team_public_model_name.as_ref();
        for (field, value) in [
            ("id", Some(id)),
            ("team_id", info.team_id.as_ref()),
            ("team_public_model_name", public),
        ] {
            if let Some(text) = value {
                row.model_info
                    .insert(field.to_owned(), Json::Text(text.clone()));
            }
        }
    }
    Ok(set)
}
