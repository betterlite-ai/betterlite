use std::io;
use std::sync::{Arc, PoisonError};

use super::{ProductionStartup, PromptDetectors, TimezoneFailure, VERBOSE_TARGETS};
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{Db, Env, StepResult};
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::{
    OpenDatabase, lifecycle::LifecycleInputs, open_database, run_migrations, settings,
};
use crate::startup_checks::detectors::attach_router_to_detectors;
use crate::startup_checks::ui_settings::sync_ui_settings;
use crate::verbose_levels::{LevelPlan, LogLevel};
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::{types::Config, ui_settings as ui};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::{auth_reconnect::clock::SystemClock, db_lifecycle::HealthFailureReporter};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::ui_settings_state::projection::GeneralSettingsTarget::Store;
use betterlite_server_management::ui_settings_state::repository::DatabaseUiSettingsRepository;
use jiff::tz::TimeZoneDatabase;
use tokio::task::JoinSet;
use tracing_subscriber::filter::LevelFilter;

pub(super) fn apply_verbose_levels(startup: &ProductionStartup, plan: LevelPlan) {
    let Some(mut targets) = startup.reload.clone_current() else {
        return;
    };
    let levels = [plan.package, plan.router, plan.proxy];
    for (target, level) in VERBOSE_TARGETS.into_iter().zip(levels) {
        let filter = match level {
            Some(LogLevel::Info) => LevelFilter::INFO,
            Some(LogLevel::Debug) => LevelFilter::DEBUG,
            None => continue,
        };
        targets = targets.with_target(target, filter);
    }
    if let Err(error) = startup.reload.modify(|held| *held = targets) {
        tracing::warn!("Could not apply the configured log levels: {error}");
    }
}

pub(super) async fn configure_timezones(
    startup: &ProductionStartup,
    config: &Config,
) -> StepResult<()> {
    let Some(directory) = config.sections.user_info.timezone_directory.clone() else {
        return Ok(());
    };
    let rendered = directory.display().to_string();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || TimeZoneDatabase::from_dir(&directory));
    let Some(outcome) = tasks.join_next().await else {
        return Err(StepError::new(
            "configure_timezones",
            io::Error::other("the timezone loader did not run"),
        ));
    };
    let zones = outcome
        .map_err(|error| StepError::new("configure_timezones", error))?
        .map_err(|source| {
            StepError::new(
                "configure_timezones",
                TimezoneFailure {
                    directory: rendered,
                    source,
                },
            )
        })?;
    *startup.zones.lock().unwrap_or_else(PoisonError::into_inner) = zones;
    Ok(())
}

pub(super) async fn database_setup(
    startup: &ProductionStartup,
    config: &Config,
    env: &Env,
    lookup: &SecretLookup,
    reporter: Arc<dyn HealthFailureReporter>,
    state: Arc<ProxyState>,
    availability: Arc<Availability>,
) -> StepResult<Option<OpenDatabase>> {
    let secrets = settings::startup_secrets(config, env, lookup)
        .map_err(|error| StepError::new("database_setup", error))?;
    *startup
        .master_key
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = secrets.master_key;
    let inputs = LifecycleInputs {
        writer_generation: None,
        reader_generation: None,
        reporter,
        clock: Arc::new(SystemClock),
        health_check_disabled: secrets.health_check_disabled,
        reader: None,
        state,
    };
    open_database(config, env, None, availability, inputs)
        .await
        .map_err(|error| StepError::new("database_setup", error))
}

pub(super) async fn migrate_step(
    startup: &ProductionStartup,
    db: Db<'_>,
    cfg: &Config,
) -> StepResult<()> {
    let key = startup.cached_master_key(cfg);
    run_migrations(db, cfg, key.as_ref())
        .await
        .map(|_| ())
        .map_err(|error| StepError::new("migrations", error))
}

pub(super) async fn attach_prompt_injection(
    startup: &ProductionStartup,
    cfg: &Config,
) -> StepResult<()> {
    let names: Vec<String> = cfg
        .model_list
        .iter()
        .map(|item| item.model_name.clone())
        .collect();
    let model_names = (!names.is_empty()).then_some(names.as_slice());
    let mut held = startup.detectors.write().await;
    let detectors = PromptDetectors::edit(&mut held)?;
    attach_router_to_detectors(&mut detectors.entries, model_names)
        .map_err(|error| StepError::new("prompt_injection", error))?;
    detectors.ready = true;
    drop(held);
    Ok(())
}
pub(super) fn general_settings_store(cfg: &Config) -> SettingsStore {
    let parts = &cfg.sections;
    let flag = JsonValue::Bool;
    let rbac = &parts.management_rbac;
    let editable = &parts.team_admin_fields.editable_team_fields;
    let refresh = parts.background_job_settings.disable_model_info_refresh;
    let mut values = ui::UiSettingsDict::new();
    for key in cfg.document.general_settings.keys() {
        let value = match key.as_str() {
            ui::HEALTH_DETAILS_SETTING => flag(parts.health_readiness.allow_public_details),
            ui::CLIENT_HEADERS_SETTING => flag(parts.request_headers.forward_client_headers),
            ui::PROVIDER_HEADERS_SETTING => flag(parts.request_intake.forwarding.general),
            ui::DISABLE_AGENTS_SETTING => flag(rbac.agents.disabled),
            ui::TEAM_ADMIN_AGENTS_SETTING => flag(rbac.agents.team_admins_allowed),
            ui::DISABLE_VECTOR_STORES_SETTING => flag(rbac.vector_stores.disabled),
            ui::TEAM_ADMIN_VECTOR_STORES => flag(rbac.vector_stores.team_admins_allowed),
            ui::DISABLE_CUSTOM_KEYS_SETTING => flag(parts.key_access.disable_custom_api_keys),
            ui::DISABLE_ORG_KEY_GENERATE => flag(parts.org_admin_keys.key_generation_disabled),
            "disable_model_info_refresh" => JsonValue::from(refresh),
            "team_admin_editable_team_fields" => JsonValue::from(editable.clone()),
            _ => continue,
        };
        values.insert(key.clone(), value);
    }
    let mut settings = SettingsStore::from(Section::GeneralSettings);
    settings.load_yaml(values);
    settings
}
pub(super) async fn ui_settings_step<'run>(
    startup: &'run ProductionStartup,
    db: Db<'run>,
    cfg: &'run Config,
) -> StepResult<SettingsStore> {
    let repository = DatabaseUiSettingsRepository {
        store: db.store.as_ref(),
        availability: db.availability.as_ref(),
    };
    let mut settings = general_settings_store(cfg);
    sync_ui_settings(Some(&repository), Store(&mut settings)).await;
    Ok(startup.retain_live_settings(settings))
}
