use std::sync::{Arc, PoisonError};

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::{auth_reconnect::clock::SystemClock, db_lifecycle::HealthFailureReporter};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::ui_settings_state::projection::GeneralSettingsTarget;
use betterlite_server_management::ui_settings_state::repository::{
    DatabaseUiSettingsRepository, UiSettingsRepository,
};
use jiff::tz::TimeZoneDatabase;
use tracing_subscriber::filter::{LevelFilter, Targets};

use super::ProductionStartup;
use super::{TimezoneFailure, VERBOSE_TARGETS, config_json};
use crate::db_config_overlay::state::settings_mapping;
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{Db, Env, StepFuture, StepResult};
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::{
    OpenDatabase, lifecycle::LifecycleInputs, open_database, run_migrations, settings,
};
use crate::startup_checks::detectors::attach_router_to_detectors;
use crate::startup_checks::jwt::init_jwt_auth;
use crate::startup_checks::stores::agents::RegistryAgents;
use crate::startup_checks::ui_settings::sync_ui_settings;
use crate::verbose_levels::{LevelPlan, LogLevel};

pub(super) fn apply_verbose_levels(startup: &ProductionStartup, plan: LevelPlan) {
    let Some(mut targets) = startup.reload.clone_current() else {
        return;
    };
    let levels = [plan.package, plan.router, plan.proxy];
    for (target, level) in VERBOSE_TARGETS.into_iter().zip(levels) {
        let filter = match level {
            Some(LogLevel::Info) => LevelFilter::INFO,
            Some(LogLevel::Debug) => LevelFilter::DEBUG,
            None => current_level(&targets, target),
        };
        targets = targets.with_target(target, filter);
    }
    if let Err(error) = startup.reload.modify(|held| *held = targets) {
        tracing::warn!("Could not apply the configured log levels: {error}");
    }
}

fn current_level(targets: &Targets, target: &str) -> LevelFilter {
    let own = targets
        .iter()
        .find_map(|(name, level)| (name == target).then_some(level));
    own.or_else(|| targets.default_level())
        .unwrap_or(LevelFilter::OFF)
}

pub(super) fn configure_timezones(startup: &ProductionStartup, config: &Config) -> StepResult<()> {
    let Some(directory) = config.sections.user_info.timezone_directory.as_ref() else {
        return Ok(());
    };
    let zones = TimeZoneDatabase::from_dir(directory).map_err(|source| {
        StepError::new(
            "configure_timezones",
            TimezoneFailure {
                directory: directory.display().to_string(),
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
        state: Arc::new(ProxyState::default()),
    };
    open_database(config, env, None, Arc::new(Availability::default()), inputs)
        .await
        .map_err(|error| StepError::new("database_setup", error))
}

pub(super) fn build_jwt_auth(cfg: &Config, agents: Arc<AgentRegistry>) -> JwtHandler {
    init_jwt_auth(
        &cfg.sections.jwt_settings,
        Arc::new(RegistryAgents { registry: agents }),
        JwtHandler::default(),
    )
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

pub(super) fn attach_prompt_injection(startup: &ProductionStartup, cfg: &Config) -> StepResult<()> {
    let names: Vec<String> = cfg
        .model_list
        .iter()
        .map(|item| item.model_name.clone())
        .collect();
    let model_names = (!names.is_empty()).then_some(names.as_slice());
    let mut detectors = startup
        .detectors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    attach_router_to_detectors(&mut detectors, model_names)
        .map_err(|error| StepError::new("prompt_injection", error))
}

pub(super) fn general_settings_store(cfg: &Config) -> SettingsStore {
    let mut settings = SettingsStore::from(Section::GeneralSettings);
    let general = config_json(&cfg.document.general_settings);
    settings.load_yaml(settings_mapping(Some(&general)));
    settings
}

pub(super) fn sync_ui_settings_step<'run>(
    db: Db<'run>,
    cfg: &'run Config,
) -> StepFuture<'run, SettingsStore> {
    Box::pin(async move {
        let repository = DatabaseUiSettingsRepository {
            store: db.store.as_ref(),
            availability: db.availability.as_ref(),
        };
        let repository_port: &dyn UiSettingsRepository = &repository;
        let mut settings = general_settings_store(cfg);
        let target = GeneralSettingsTarget::Store(&mut settings);
        sync_ui_settings(Some(repository_port), target).await;
        Ok::<SettingsStore, StepError>(settings)
    })
}
