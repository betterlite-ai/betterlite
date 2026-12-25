use super::{
    decode::{SearchKind, SearchSettings, decode_search_settings},
    error::SearchError,
    state::SearchState,
};
use crate::{
    config_overlay_port::ConfigOverlayPort,
    settings_services::{
        config::settings_block,
        error::SettingsUpdateError,
        projection::settings_with_schema,
        response::{SettingsResponse, SettingsUpdateResponse},
        service::{SettingsUpdate, SettingsUpdatePorts, update_litellm_setting},
    },
};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, audit_identity, caller_identity};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::PoisonError;

#[derive(Serialize)]
pub(super) struct SearchResponse {
    #[serde(flatten)]
    pub(super) settings: SettingsResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) active_on_this_pod: Option<bool>,
}

pub(super) async fn read(
    state: &SearchState,
    overlay: &dyn ConfigOverlayPort,
    kind: SearchKind,
) -> Result<SearchResponse, SearchError> {
    if state.database.is_none() {
        return Err(SearchError::MissingDatabase(kind));
    }
    let config = overlay
        .reload_config()
        .await
        .map_err(SettingsUpdateError::from)?;
    let (values, active_on_this_pod) = match kind {
        SearchKind::WebSearch => {
            let registered = active(state);
            (
                websearch_values(&config.values, registered),
                Some(registered),
            )
        }
        SearchKind::Semantic | SearchKind::ToolSearch => (
            settings_block(&config.values, kind.setting().as_str())
                .map_err(SettingsUpdateError::from)?,
            None,
        ),
    };
    let settings = decode_search_settings(&serde_json::to_vec(&values)?, kind)
        .map_err(|error| SearchError::Stored(Box::new(error)))?;
    Ok(SearchResponse {
        settings: settings_with_schema(&settings.record(kind)?),
        active_on_this_pod,
    })
}

fn websearch_values(
    config: &BTreeMap<String, JsonValue>,
    registered: bool,
) -> BTreeMap<String, JsonValue> {
    let mut values: BTreeMap<_, _> = config
        .get("litellm_settings")
        .and_then(JsonValue::as_object)
        .and_then(|section| section.get("websearch_interception_params"))
        .and_then(JsonValue::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    values
        .entry("enabled".to_owned())
        .or_insert(JsonValue::Bool(registered));
    values
}

fn active(state: &SearchState) -> bool {
    let callbacks = state
        .callbacks
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let found = [
        CallbackList::Callbacks,
        CallbackList::Success,
        CallbackList::Failure,
        CallbackList::Input,
        CallbackList::Service,
    ]
    .iter()
    .flat_map(|list| callbacks.list_identities(*list))
    .any(|identity| {
        matches!(
            identity.class_name.as_str(),
            "WebSearchInterceptionLogger" | "websearch_interception"
        )
    });
    drop(callbacks);
    found
}

pub(super) async fn update(
    state: &SearchState,
    overlay: &dyn ConfigOverlayPort,
    caller: &Principal,
    kind: SearchKind,
    settings: &SearchSettings,
) -> Result<SettingsUpdateResponse, SearchError> {
    if caller_identity(caller)?.user_role.as_deref() != Some(PROXY_ADMIN_ROLE) {
        return Err(SearchError::Forbidden(kind));
    }
    let record = settings.record(kind)?;
    let identity = audit_identity(caller)?;
    let ports = SettingsUpdatePorts {
        overlay,
        database: state.database.as_deref(),
        runtime: state.runtime.as_ref(),
        audit: state.audit.as_ref(),
    };
    let success_message = kind.message();
    let command = SettingsUpdate {
        record: &record,
        setting: kind.setting(),
        success_message: &success_message,
        admin: &identity,
    };
    let mut current = ProxyConfigState {
        general_settings: state.config.general_settings.clone(),
        router_settings: state.config.router_settings.clone(),
        litellm_settings: state.config.litellm_settings.clone(),
        environment_variables: state.config.environment_variables.clone(),
        config_file_path: state.config.config_file_path.clone(),
        store_model_in_db: state.config.store_model_in_db,
        snapshot: state.config.snapshot.clone(),
    };
    let response = update_litellm_setting(ports, &mut current, &command).await?;
    if kind != SearchKind::ToolSearch
        && state.database.is_some()
        && let Err(error) = state.reinitialize.reload(kind).await
    {
        tracing::warn!(%error, "could not immediately reload search settings");
    }
    Ok(response)
}
