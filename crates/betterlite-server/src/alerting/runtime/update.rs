use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::{ConfigError, EnvironmentLookup};
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::{
    AlertType, DEFAULT_DAILY_REPORT_FREQUENCY,
};
use betterlite_config::sections::alert_settings::webhooks::{
    RawWebhookUrl, resolve_alerting_webhooks,
};
use betterlite_env::number;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use serde::Deserialize;

use crate::router_views::RouterViews;

use super::environment::SizedEnvironment;
use super::settings::RuntimeSettings;

const DAILY_REPORT_FREQUENCY_VARIABLE: &str = "SLACK_DAILY_REPORT_FREQUENCY";

// the two SlackAlerting.update_values branches that call _ensure_periodic_flush_task
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlushRequest {
    Destinations,
    Args,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RuntimeUpdate {
    pub alerting: Option<Vec<AlertDestination>>,
    pub alerting_threshold_seconds: Option<f64>,
    pub alert_types: Option<Vec<AlertType>>,
    pub alerting_args: Option<RawAlertingArgs>,
    pub alert_type_config: Option<BTreeMap<AlertType, RawAlertTypeConfig>>,
    pub alert_to_webhook_url: Option<BTreeMap<AlertType, RawWebhookUrl>>,
    // an in-process router handle, so it never comes from the wire
    #[serde(skip)]
    pub router: Option<Arc<RouterViews>>,
}

pub struct UpdateOutcome {
    pub flushes: Vec<FlushRequest>,
    pub failure: Option<ConfigError>,
}

// SlackAlerting.update_values: each supplied field in source order, None leaves the old value
#[must_use]
pub fn apply_update(
    settings: &mut RuntimeSettings,
    update: RuntimeUpdate,
    environment: &(dyn EnvironmentLookup + Send + Sync),
    environment_frequency: u32,
) -> UpdateOutcome {
    let lookup = SizedEnvironment::new(environment);
    let mut flushes = Vec::new();
    apply_leading(settings, &update, &mut flushes);
    let failure = apply_trailing(
        settings,
        update,
        &lookup,
        environment_frequency,
        &mut flushes,
    )
    .err();
    UpdateOutcome { flushes, failure }
}

fn apply_leading(
    settings: &mut RuntimeSettings,
    update: &RuntimeUpdate,
    flushes: &mut Vec<FlushRequest>,
) {
    if let Some(destinations) = &update.alerting {
        settings.alerting = Some(destinations.clone());
        flushes.push(FlushRequest::Destinations);
    }
    if let Some(threshold) = update.alerting_threshold_seconds {
        settings.alerting_threshold_seconds = threshold;
    }
    if let Some(alert_types) = &update.alert_types {
        settings.alert_types = alert_types.clone();
    }
}

fn apply_trailing(
    settings: &mut RuntimeSettings,
    update: RuntimeUpdate,
    environment: &SizedEnvironment<'_>,
    environment_frequency: u32,
    flushes: &mut Vec<FlushRequest>,
) -> Result<(), ConfigError> {
    if let Some(raw_args) = update.alerting_args {
        apply_args(settings, raw_args, environment, environment_frequency)?;
        flushes.push(FlushRequest::Args);
    }
    if let Some(configs) = update.alert_type_config {
        apply_digest_config(settings, configs, environment)?;
    }
    if let Some(webhooks) = update.alert_to_webhook_url {
        apply_webhooks(settings, webhooks, environment)?;
    }
    if let Some(router) = update.router {
        settings.router = Some(router);
    }
    Ok(())
}

fn apply_args(
    settings: &mut RuntimeSettings,
    raw_args: RawAlertingArgs,
    environment: &SizedEnvironment<'_>,
    environment_frequency: u32,
) -> Result<(), ConfigError> {
    let args = raw_args.resolve(environment, environment_frequency)?;
    settings.alerting_args = args;
    Ok(())
}

fn apply_digest_config(
    settings: &mut RuntimeSettings,
    configs: BTreeMap<AlertType, RawAlertTypeConfig>,
    environment: &SizedEnvironment<'_>,
) -> Result<(), ConfigError> {
    for (alert_type, raw_config) in configs {
        let config = raw_config.resolve(alert_type, environment)?;
        settings.alert_type_config.insert(alert_type, config);
    }
    Ok(())
}

// resolving the whole map first keeps a missing variable from half-merging it
fn apply_webhooks(
    settings: &mut RuntimeSettings,
    webhooks: BTreeMap<AlertType, RawWebhookUrl>,
    environment: &SizedEnvironment<'_>,
) -> Result<(), ConfigError> {
    let resolved = resolve_alerting_webhooks(webhooks, environment)?;
    settings
        .alert_to_webhook_url
        .get_or_insert_with(BTreeMap::new)
        .extend(resolved);
    Ok(())
}

// SlackAlertingArgs reads this at import; the runtime reads it once and reuses it for every update
pub fn environment_frequency(
    environment: &(dyn EnvironmentLookup + Send + Sync),
) -> Result<u32, ConfigError> {
    let Some(text) = environment.lookup(DAILY_REPORT_FREQUENCY_VARIABLE) else {
        return Ok(DEFAULT_DAILY_REPORT_FREQUENCY);
    };
    let frequency = number::<u32>(DAILY_REPORT_FREQUENCY_VARIABLE, &text)?;
    Ok(frequency.unwrap_or(DEFAULT_DAILY_REPORT_FREQUENCY))
}
