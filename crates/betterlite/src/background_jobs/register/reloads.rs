use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::{BackgroundScheduler, DbObjectReloads};
use crate::background_jobs::{
    ADD_DEPLOYMENT_JOB_ID, PERIODIC_RELOAD_JOB_ID, RELOAD_MCP_SERVERS_JOB_ID,
    RELOAD_SEARCH_TOOLS_JOB_ID,
};
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{BoxFuture, JobFn, JobSpec};
use crate::scheduled_job_stagger::NextRunTime;

use super::{env_flag, env_integer, json_text, setting_flag};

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

    scheduler.insert_job(JobSpec {
        id: PERIODIC_RELOAD_JOB_ID.to_owned(),
        trigger: Box::new(IntervalTrigger { seconds: interval }),
        run: Arc::clone(&inputs.handles.periodic_reload),
        replace_existing: true,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: misfire,
        max_instances: None,
    })?;

    inputs.auth_invalidation.start();

    if store_model_in_db {
        let sync = Arc::clone(&inputs.deployment_sync);
        let run: JobFn = Arc::new(move || -> BoxFuture<'static, ()> {
            let tick_sync = Arc::clone(&sync);
            Box::pin(async move { tick_sync.add_deployment().await })
        });
        scheduler.insert_job(JobSpec {
            id: ADD_DEPLOYMENT_JOB_ID.to_owned(),
            trigger: Box::new(IntervalTrigger { seconds: interval }),
            run,
            replace_existing: true,
            next_run_time: NextRunTime::Unset,
            misfire_grace_seconds: misfire,
            max_instances: None,
        })?;
        inputs.deployment_sync.add_deployment().await;
        inputs.deployment_sync.start_config_sync();
    } else {
        inputs.db_object_sync.init_mcp_servers().await;
        inputs.db_object_sync.reload_search_tools().await;
        let search_tools = reload_job(Arc::clone(&inputs.db_object_sync), DbReload::SearchTools);
        scheduler.insert_job(JobSpec {
            id: RELOAD_SEARCH_TOOLS_JOB_ID.to_owned(),
            trigger: Box::new(IntervalTrigger { seconds: interval }),
            run: search_tools,
            replace_existing: true,
            next_run_time: NextRunTime::Unset,
            misfire_grace_seconds: misfire,
            max_instances: None,
        })?;
        let mcp_servers = reload_job(Arc::clone(&inputs.db_object_sync), DbReload::McpServers);
        scheduler.insert_job(JobSpec {
            id: RELOAD_MCP_SERVERS_JOB_ID.to_owned(),
            trigger: Box::new(IntervalTrigger { seconds: interval }),
            run: mcp_servers,
            replace_existing: true,
            next_run_time: NextRunTime::Unset,
            misfire_grace_seconds: misfire,
            max_instances: None,
        })?;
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
    let from_environment = env_flag(&inputs.environment, "STORE_MODEL_IN_DB")?;
    let enabled = from_environment.unwrap_or(false) || configured;
    if enabled {
        return Ok(true);
    }
    match inputs.config_params.read("general_settings").await {
        Ok(Some(JsonValue::Object(row))) => {
            let stored = row.get("store_model_in_db");
            if db_flag(stored) {
                tracing::info!("store_model_in_db=True loaded from DB, overriding config/env");
                return Ok(true);
            }
        }
        Ok(Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        ))
        | Ok(None) => {}
        Err(error) => tracing::debug!("Failed to check DB for store_model_in_db: {error}"),
    }
    Ok(false)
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
            return positive_reload_interval(env_integer(
                &inputs.environment,
                RELOAD_ENV,
                DEFAULT_RELOAD_SECONDS,
            )?);
        }
        Some(JsonValue::Number(number)) => match number.as_i64() {
            Some(value) => value,
            None => {
                tracing::warn!(
                    "proxy_config_reload_interval_seconds={number} must be a positive integer; falling back to 30s"
                );
                return positive_reload_interval(DEFAULT_RELOAD_SECONDS);
            }
        },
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
            return positive_reload_interval(DEFAULT_RELOAD_SECONDS);
        }
    };
    positive_reload_interval(value)
}

fn positive_reload_interval(value: i64) -> Result<u64, BackgroundJobError> {
    match u64::try_from(value) {
        Ok(seconds) if seconds > 0 => Ok(seconds),
        Ok(_non_positive) | Err(_negative) => {
            tracing::warn!(
                "proxy_config_reload_interval_seconds={value} must be a positive integer; falling back to 30s"
            );
            super::interval_seconds(DEFAULT_RELOAD_SECONDS, RELOAD_KEY)
        }
    }
}
