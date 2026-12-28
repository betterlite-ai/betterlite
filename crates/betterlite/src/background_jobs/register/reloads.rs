use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::{BackgroundScheduler, DbObjectReloads};
use crate::background_jobs::{
    ADD_DEPLOYMENT_JOB_ID, PERIODIC_RELOAD_JOB_ID, RELOAD_MCP_SERVERS_JOB_ID,
    RELOAD_SEARCH_TOOLS_JOB_ID,
};
use crate::deployment_sync::ports::ConfigParams;
use crate::job_scheduler::{BoxFuture, JobFn};

use super::{env_parsed, interval_spec, json_text, setting_flag};

const RELOAD_KEY: &str = "proxy_config_reload_interval_seconds";
const RELOAD_ENV: &str = "PROXY_CONFIG_RELOAD_INTERVAL_SECONDS";
const DEFAULT_RELOAD_SECONDS: i64 = 30;

#[derive(Clone, Copy)]
enum DbReload {
    SearchTools,
    McpServers,
}

pub(super) async fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    let store_model_in_db = resolve_store_model_in_db(inputs).await?;
    let interval = reload_interval(inputs)?;
    let misfire = Some(inputs.defaults.misfire_grace_seconds);
    let periodic = Arc::clone(&inputs.handles.periodic_reload);
    let reload_spec = interval_spec(PERIODIC_RELOAD_JOB_ID, interval, periodic, misfire);
    scheduler.insert_job(reload_spec)?;
    inputs.auth_invalidation.start();
    if store_model_in_db {
        let sync = Arc::clone(&inputs.deployment_sync);
        let run: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
            let tick_sync = Arc::clone(&sync);
            Box::pin(async move { tick_sync.add_deployment().await })
        });
        let deployment_spec = interval_spec(ADD_DEPLOYMENT_JOB_ID, interval, run, misfire);
        scheduler.insert_job(deployment_spec)?;
        inputs.deployment_sync.add_deployment().await;
        inputs.deployment_sync.start_config_sync();
    } else {
        inputs.db_object_sync.init_mcp_servers().await;
        inputs.db_object_sync.reload_search_tools().await;
        for (id, reload) in [
            (RELOAD_SEARCH_TOOLS_JOB_ID, DbReload::SearchTools),
            (RELOAD_MCP_SERVERS_JOB_ID, DbReload::McpServers),
        ] {
            let run = reload_job(Arc::clone(&inputs.db_object_sync), reload);
            let db_reload_spec = interval_spec(id, interval, run, misfire);
            scheduler.insert_job(db_reload_spec)?;
        }
    }
    inputs.tuning.enforce().await?;
    Ok(())
}

fn reload_job(port: Arc<dyn DbObjectReloads>, reload: DbReload) -> JobFn {
    Arc::new(move || -> BoxFuture<'static, ()> {
        let tick_port = Arc::clone(&port);
        Box::pin(async move {
            match reload {
                DbReload::SearchTools => tick_port.reload_search_tools().await,
                DbReload::McpServers => tick_port.reload_mcp_servers().await,
            }
        })
    })
}

async fn resolve_store_model_in_db(
    inputs: &BackgroundJobInputs,
) -> Result<bool, BackgroundJobError> {
    let configured = setting_flag(&inputs.general_settings, "store_model_in_db")?;
    let from_environment = env_parsed(
        &inputs.environment,
        "STORE_MODEL_IN_DB",
        betterlite_env::flag,
    )?;
    let enabled = from_environment.unwrap_or(false) || configured;
    if enabled {
        return Ok(true);
    }
    Ok(storage_override(inputs.config_params.as_ref()).await)
}

pub(crate) async fn storage_override(params: &dyn ConfigParams) -> bool {
    match params.read("general_settings").await {
        Ok(Some(JsonValue::Object(row))) => {
            let stored = row.get("store_model_in_db");
            if db_flag(stored) {
                tracing::info!("store_model_in_db=True loaded from DB, overriding config/env");
                return true;
            }
        }
        Ok(
            Some(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            )
            | None,
        ) => {}
        Err(error) => tracing::debug!("Failed to check DB for store_model_in_db: {error}"),
    }
    false
}

fn db_flag(value: Option<&JsonValue>) -> bool {
    match value {
        Some(JsonValue::Bool(flag)) => *flag,
        Some(JsonValue::String(text)) => text.to_lowercase() == "true",
        Some(
            JsonValue::Null | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        )
        | None => false,
    }
}

fn reload_interval(inputs: &BackgroundJobInputs) -> Result<u64, BackgroundJobError> {
    let value = match inputs.general_settings.get(RELOAD_KEY) {
        None | Some(JsonValue::Null) => {
            return Ok(positive_reload_interval(
                env_parsed::<i64>(&inputs.environment, RELOAD_ENV, betterlite_env::number)?
                    .unwrap_or(DEFAULT_RELOAD_SECONDS),
            ));
        }
        Some(JsonValue::Number(number)) => {
            let Some(seconds) = number.as_i64() else {
                tracing::warn!(
                    "proxy_config_reload_interval_seconds={number} must be a positive integer; falling back to 30s"
                );
                return Ok(positive_reload_interval(DEFAULT_RELOAD_SECONDS));
            };
            seconds
        }
        Some(
            value @ (JsonValue::Bool(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_)),
        ) => {
            tracing::warn!(
                "proxy_config_reload_interval_seconds={} must be a positive integer; falling back to 30s",
                json_text(value)
            );
            return Ok(positive_reload_interval(DEFAULT_RELOAD_SECONDS));
        }
    };
    Ok(positive_reload_interval(value))
}

fn positive_reload_interval(value: i64) -> u64 {
    if let Ok(seconds) = u64::try_from(value)
        && seconds > 0
    {
        return seconds;
    }
    tracing::warn!(
        "proxy_config_reload_interval_seconds={value} must be a positive integer; falling back to 30s"
    );
    DEFAULT_RELOAD_SECONDS.unsigned_abs()
}
