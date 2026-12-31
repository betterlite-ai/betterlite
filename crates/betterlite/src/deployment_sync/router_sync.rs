use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::fallback_budget::ROUTER_FALLBACK_BUDGET_CHECK;
use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::db_row_decrypt::deployments::decrypt_model_rows;
use secrecy::ExposeSecret as _;

use super::DeploymentSync;
use super::error::DeploymentSyncError;
use super::json::config_object;
use super::lock;
use super::ports::RouterBuild;
use super::router_settings;
use crate::background_jobs::bodies::finops::setup::{VantageEvents, bind};
use crate::db_object_sync::search_tools::config::ConfigSearchTool;
use crate::db_object_sync::search_tools::parse::parse_search_tools;
use crate::lifespan::ports::Env;

const MODEL_LIST: &str = "model_list";
const MODEL_NAME: &str = "model_name";
const LITELLM_PARAMS: &str = "litellm_params";
const MODEL_INFO: &str = "model_info";

impl VantageEvents {
    pub(crate) fn install(self, sync: &DeploymentSync, settings: &CallbackSettings, env: &Env) {
        let registration = bind(self, settings, env);
        let mut callbacks = lock(&sync.callbacks);
        callbacks.vantage = Some(registration);
    }
}

// _update_llm_router: the config reload and the search tools, then delete and add, then callbacks and router settings
pub(super) async fn update_llm_router(
    sync: &DeploymentSync,
    rows: Option<&[ProxyModelTable]>,
    db: Option<PrismaClient<'_>>,
    still_desired: &mut Option<BTreeSet<String>>,
) -> Result<(), DeploymentSyncError> {
    let config = match sync.ports.config.reload_config().await {
        Ok(config) => Some(config),
        Err(error) => {
            tracing::warn!(
                "Failed to load config in _update_llm_router: {error}. Proceeding with model loading using cached/empty config."
            );
            None
        }
    };
    let environment = sync.data.environment.lock().await.clone();
    let search_tools = match &config {
        Some(loaded) => {
            match parse_search_tools(&loaded.values, &sync.data.secrets, &environment).await {
                Ok(tools) => tools,
                Err(error) => {
                    tracing::warn!(
                        "Failed to load config in _update_llm_router: {error}. Proceeding with model loading using cached/empty config."
                    );
                    None
                }
            }
        }
        None => None,
    };
    let Some(found) = rows else {
        tracing::warn!(
            "_update_llm_router: DB model fetch returned None (transient failure). Skipping router update to preserve existing deployments."
        );
        return Ok(());
    };
    *still_desired = change_router(sync, found, search_tools, &environment).await;
    if let Some(loaded) = config {
        let mut callbacks = lock(&sync.callbacks);
        callbacks.sync_with_environment(loaded.values.get("litellm_settings"), &environment)?;
    }
    router_settings::add_router_settings_from_db(sync, db).await
}

// the try around _delete_deployment and _add_deployment: a failure is logged and the ids stay as they were
async fn change_router(
    sync: &DeploymentSync,
    rows: &[ProxyModelTable],
    search_tools: Option<Vec<ConfigSearchTool>>,
    environment: &BTreeMap<String, String>,
) -> Option<BTreeSet<String>> {
    let mut still_desired = None;
    if let Err(error) =
        try_change_router(sync, rows, search_tools, environment, &mut still_desired).await
    {
        tracing::error!("Error adding/deleting model to llm_router: {error}");
    }
    still_desired
}

async fn try_change_router(
    sync: &DeploymentSync,
    rows: &[ProxyModelTable],
    search_tools: Option<Vec<ConfigSearchTool>>,
    environment: &BTreeMap<String, String>,
    still_desired: &mut Option<BTreeSet<String>>,
) -> Result<(), DeploymentSyncError> {
    if !sync.ports.router.exists() && sync.master_key_set {
        let deployments = decrypt_model_rows(
            rows,
            sync.data.cipher.as_ref(),
            &sync.data.secrets,
            environment,
            sync.data.warnings.as_ref(),
        )
        .await?;
        let has_tools = search_tools.as_ref().is_some_and(|tools| !tools.is_empty());
        if deployments.is_empty() && !has_tools {
            return Ok(());
        }
        sync.ports
            .router
            .build(RouterBuild {
                deployments,
                search_tools,
                fallback_budget_check: &ROUTER_FALLBACK_BUDGET_CHECK,
            })
            .await;
        return Ok(());
    }
    if let (true, Some(tools)) = (sync.ports.router.exists(), search_tools) {
        sync.ports.router.set_search_tools(tools);
    }
    *still_desired = delete_deployments(sync, rows, environment).await?;
    add_deployments(sync, rows, environment).await
}

// _delete_deployment: the ids the database and the config want, minus the ones the router holds that neither names
async fn delete_deployments(
    sync: &DeploymentSync,
    rows: &[ProxyModelTable],
    environment: &BTreeMap<String, String>,
) -> Result<Option<BTreeSet<String>>, DeploymentSyncError> {
    if !sync.ports.router.exists() {
        return Ok(None);
    }
    let mut combined: BTreeSet<String> =
        rows.iter().map(|row| row.fields.model_id.clone()).collect();
    let config = match sync.ports.config.reload_config().await {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(
                "Failed to load config in _delete_deployment: {error}. Skipping deployment cleanup to avoid removing valid models."
            );
            return Ok(None);
        }
    };
    let router_ids = sync.ports.router.model_ids();
    let kept = match config.values.get(MODEL_LIST) {
        None | Some(JsonValue::Null) => keep_config_deployments(sync, &router_ids),
        Some(JsonValue::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                let id = config_model_id(entry, index, &sync.data.secrets, environment).await?;
                combined.insert(id);
            }
            BTreeSet::new()
        }
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Object(_),
        ) => {
            return Err(DeploymentSyncError::NotAList { field: MODEL_LIST });
        }
    };
    for id in &router_ids {
        if combined.contains(id) || kept.contains(id) {
            continue;
        }
        sync.ports.router.delete_deployment(id);
    }
    combined.extend(kept);
    Ok(Some(combined))
}

// the model_list-is-None branch: the deployments the file defined stay, since the config could not confirm them
fn keep_config_deployments(
    sync: &DeploymentSync,
    router_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let kept: BTreeSet<String> = router_ids
        .iter()
        .filter(|id| sync.ports.router.db_model(id.as_str()) == Some(false))
        .cloned()
        .collect();
    if !kept.is_empty() {
        tracing::warn!(
            "Config read in _delete_deployment returned no model_list. Keeping {} config-defined deployments to avoid removing valid models.",
            kept.len()
        );
    }
    kept
}

// _add_deployment: each row decrypted, validated and upserted; an invalid row is logged and skipped by B8382's reader
pub(super) async fn add_deployments(
    sync: &DeploymentSync,
    rows: &[ProxyModelTable],
    environment: &BTreeMap<String, String>,
) -> Result<(), DeploymentSyncError> {
    if !sync.ports.router.exists() {
        return Ok(());
    }
    let deployments = decrypt_model_rows(
        rows,
        sync.data.cipher.as_ref(),
        &sync.data.secrets,
        environment,
        sync.data.warnings.as_ref(),
    )
    .await?;
    for deployment in deployments {
        let _added = sync.ports.router.upsert_deployment(deployment);
    }
    Ok(())
}

// one config model_list entry and its id: model_info.id as written, or the stable id over the resolved params
async fn config_model_id(
    entry: &JsonValue,
    index: usize,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<String, DeploymentSyncError> {
    let model = config_object(entry).ok_or(DeploymentSyncError::ModelEntry { index })?;
    let Some(Json::Text(model_name)) = model.get(MODEL_NAME) else {
        return Err(DeploymentSyncError::ModelName { index });
    };
    let Some(Json::Object(params)) = model.get(LITELLM_PARAMS) else {
        return Err(DeploymentSyncError::ModelParams { index });
    };
    let mut resolved = JsonObject::new();
    for (key, value) in params {
        resolved.insert(
            key.clone(),
            resolve_config_param(value, secrets, environment).await?,
        );
    }
    let info = match model.get(MODEL_INFO) {
        None | Some(Json::Null) => return Ok(generate_model_id(model_name, &resolved)),
        Some(Json::Object(info)) => info,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(DeploymentSyncError::ModelInfo { index });
        }
    };
    match info.get("id") {
        None | Some(Json::Null) => Ok(generate_model_id(model_name, &resolved)),
        Some(Json::Text(id)) => Ok(id.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(DeploymentSyncError::ModelId { index })
        }
    }
}

// _delete_deployment's os.environ/ pass: a config param that names a secret is replaced before the id is hashed
async fn resolve_config_param(
    value: &Json,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<Json, DeploymentSyncError> {
    let Json::Text(text) = value else {
        return Ok(value.clone());
    };
    if !text.starts_with("os.environ/") {
        return Ok(value.clone());
    }
    let resolved = secrets.get_secret_str(environment, text, None).await?;
    Ok(resolved.map_or(Json::Null, |secret| {
        Json::Text(secret.expose_secret().to_owned())
    }))
}
