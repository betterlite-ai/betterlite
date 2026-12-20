use std::collections::BTreeMap;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, SlackAlertingArgs,
};
use betterlite_config::sections::alert_settings::webhooks::{
    RawWebhookUrl, WebhookUrl, resolve_alerting_webhooks,
};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::alerting::runtime::settings::RuntimeSettings;
use betterlite_server::alerting::runtime::update::{
    FlushRequest, RuntimeUpdate, apply_update, environment_frequency,
};
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

// SlackAlerting.__init__'s default for alerting_threshold
const DEFAULT_THRESHOLD_SECONDS: f64 = 300.0;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    // the raw settings and update keep their typed forms here: RawAlertingArgs and RuntimeUpdate move once
    settings: serde_json::Value,
    update: serde_json::Value,
    #[serde(default)]
    environment: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsInput {
    alerting: Option<Vec<AlertDestination>>,
    alerting_threshold_seconds: Option<f64>,
    alert_types: Vec<AlertType>,
    alerting_args: RawAlertingArgs,
    alert_type_config: BTreeMap<AlertType, RawAlertTypeConfig>,
    alert_to_webhook_url: Option<BTreeMap<AlertType, RawWebhookUrl>>,
}

#[derive(Serialize)]
struct Projection {
    alerting: Option<Vec<AlertDestination>>,
    alerting_threshold_seconds: f64,
    alert_types: Vec<AlertType>,
    alerting_args: ArgsView,
    alert_type_config: BTreeMap<AlertType, DigestView>,
    alert_to_webhook_url: Option<BTreeMap<AlertType, WebhookView>>,
    flush_requests: Vec<&'static str>,
    resolution_failed: bool,
}

#[derive(Serialize)]
struct ArgsView {
    daily_report_frequency: u32,
    report_check_interval: u32,
    budget_alert_ttl: u32,
    outage_alert_ttl: u32,
    region_outage_alert_ttl: u32,
    minor_outage_alert_threshold: u32,
    major_outage_alert_threshold: u32,
    max_outage_alert_list_size: u32,
    log_to_console: bool,
    daily_spend_threshold: Option<MoneyView>,
    monthly_spend_threshold: Option<MoneyView>,
    spend_anomaly_multiplier: MoneyView,
    spend_anomaly_baseline_days: u32,
    spend_anomaly_min_spend: MoneyView,
    user_spend_check_interval: u32,
}

// pydantic writes these float fields with a decimal point; Decimal keeps the value and the point
#[derive(Serialize)]
struct MoneyView(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal);

impl From<Decimal> for MoneyView {
    fn from(mut amount: Decimal) -> Self {
        if amount.scale() == 0 {
            amount.rescale(1);
        }
        Self(amount)
    }
}

#[derive(Serialize)]
struct DigestView {
    digest: bool,
    digest_interval: u32,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WebhookView {
    Single(String),
    Multiple(Vec<String>),
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let settings: SettingsInput = serde_json::from_value(input.settings.clone())?;
        let update: RuntimeUpdate = serde_json::from_value(input.update.clone())?;
        let frequency = environment_frequency(&input.environment).or_config_error()?;
        let mut state = initial_state(settings, &input.environment, frequency).or_config_error()?;
        let outcome = apply_update(&mut state, update, &input.environment, frequency);
        let projection = Projection {
            alerting: state.alerting,
            alerting_threshold_seconds: state.alerting_threshold_seconds,
            alert_types: state.alert_types,
            alerting_args: ArgsView::from(state.alerting_args),
            alert_type_config: state
                .alert_type_config
                .into_iter()
                .map(|(alert_type, config)| (alert_type, DigestView::from(config)))
                .collect(),
            alert_to_webhook_url: state.alert_to_webhook_url.map(webhook_views),
            flush_requests: outcome.flushes.into_iter().map(flush_name).collect(),
            resolution_failed: outcome.failure.is_some(),
        };
        Ok(serde_json::to_value(projection)?)
    }
}

fn initial_state(
    settings: SettingsInput,
    environment: &BTreeMap<String, String>,
    frequency: u32,
) -> Result<RuntimeSettings, ConfigError> {
    let alerting_args = settings.alerting_args.resolve(environment, frequency)?;
    let mut alert_type_config = BTreeMap::new();
    for (alert_type, raw_config) in settings.alert_type_config {
        alert_type_config.insert(alert_type, raw_config.resolve(alert_type, environment)?);
    }
    let alert_to_webhook_url = match settings.alert_to_webhook_url {
        Some(raw) => Some(resolve_alerting_webhooks(raw, environment)?),
        None => None,
    };
    Ok(RuntimeSettings {
        alerting: settings.alerting,
        alerting_threshold_seconds: settings
            .alerting_threshold_seconds
            .unwrap_or(DEFAULT_THRESHOLD_SECONDS),
        alert_types: settings.alert_types,
        alerting_args,
        alert_type_config,
        alert_to_webhook_url,
        default_webhook_url: None,
        router: None,
    })
}

fn webhook_views(webhooks: BTreeMap<AlertType, WebhookUrl>) -> BTreeMap<AlertType, WebhookView> {
    webhooks
        .into_iter()
        .map(|(alert_type, url)| (alert_type, webhook_view(url)))
        .collect()
}

const fn flush_name(request: FlushRequest) -> &'static str {
    match request {
        FlushRequest::Destinations => "destinations",
        FlushRequest::Args => "args",
    }
}

impl From<SlackAlertingArgs> for ArgsView {
    fn from(args: SlackAlertingArgs) -> Self {
        Self {
            daily_report_frequency: args.daily_report_frequency,
            report_check_interval: args.report_check_interval,
            budget_alert_ttl: args.budget_alert_ttl,
            outage_alert_ttl: args.outage_alert_ttl,
            region_outage_alert_ttl: args.region_outage_alert_ttl,
            minor_outage_alert_threshold: args.minor_outage_alert_threshold,
            major_outage_alert_threshold: args.major_outage_alert_threshold,
            max_outage_alert_list_size: args.max_outage_alert_list_size,
            log_to_console: args.log_to_console,
            daily_spend_threshold: args.daily_user_spend_threshold.map(MoneyView::from),
            monthly_spend_threshold: args.monthly_user_spend_threshold.map(MoneyView::from),
            spend_anomaly_multiplier: MoneyView::from(args.spend_anomaly_multiplier),
            spend_anomaly_baseline_days: args.spend_anomaly_baseline_days,
            spend_anomaly_min_spend: MoneyView::from(args.spend_anomaly_min_spend),
            user_spend_check_interval: args.user_spend_check_interval,
        }
    }
}

impl From<AlertTypeConfig> for DigestView {
    fn from(config: AlertTypeConfig) -> Self {
        Self {
            digest: config.digest,
            digest_interval: config.digest_interval,
        }
    }
}

fn webhook_view(url: WebhookUrl) -> WebhookView {
    match url {
        WebhookUrl::Single(secret) => WebhookView::Single(secret.expose_secret().to_owned()),
        WebhookUrl::Multiple(secrets) => WebhookView::Multiple(
            secrets
                .into_iter()
                .map(|secret| secret.expose_secret().to_owned())
                .collect(),
        ),
    }
}
