use std::sync::PoisonError;

use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_config::sections::router_weights::Weights;
use betterlite_core::api::request_intake::controls::UNTRUSTED_ROOT_CONTROL_FIELDS;
use betterlite_models::decisions::Json;
use betterlite_openai::request::ROUTER_SETTINGS_OVERRIDE_FIELD;
use betterlite_server_inference::router_weights::{Invalid, decode};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::cost_estimate_route::deployments::{DeploymentSet, DeploymentSetError};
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
