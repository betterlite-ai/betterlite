pub mod lookups;
pub mod router;
pub(crate) mod teams;

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::TagConfig;
use betterlite_logging::prometheus::budget_lookups::lookups::BudgetLookups;
use betterlite_logging::prometheus::failure::RequestedModelCatalog;
use betterlite_logging::prometheus_exporter::{
    PrometheusCollectors, PrometheusExporterError, PrometheusExporterSettings,
};
use betterlite_logging::prometheus_helpers::bounded_series_tracker::SeriesLimits;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_logging::prometheus_rate_limits::RemainingModelGroupUsage;
use betterlite_models::source::CatalogStore;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_server_ops::prometheus_hooks::budget::BudgetLookupPort;
use betterlite_server_ops::prometheus_hooks::gauges::budget_gauges;
use betterlite_server_ops::prometheus_hooks::hooks::{PrometheusHookPorts, PrometheusHooks};
use betterlite_server_ops::prometheus_hooks::settings::PrometheusHookSettings;
use betterlite_server_spend::prometheus_remaining_budget::fan_out::RemainingBudgetFanOut;

use self::router::LiveRouterPorts;
use super::{CallbackLoggers, INIT_ERROR};

// the registry the metrics route renders, the live router reads and B3883's cache and database reads
pub struct PrometheusPorts {
    pub registry: Arc<CollectorRegistry>,
    pub router: Arc<LiveRouterPorts>,
    pub budget: Arc<dyn BudgetLookups>,
    // the one live cost map, Shared.model_cost in production
    pub model_cost: Arc<CatalogStore>,
}

// the config values PrometheusLogger reads; no section reads the label switches, so they keep the schema defaults
pub(super) struct PrometheusConfig {
    exporter: PrometheusExporterSettings,
    labels: PrometheusLabelSettings,
    limits: SeriesLimits,
    budget_timeout: Duration,
}

impl PrometheusConfig {
    pub(super) fn new(config: &Config) -> Self {
        let section = &config.sections.prometheus_exporter;
        let emit_input_length = section.prometheus_emit_input_sequence_length_label; // ast-grep-ignore: no-long-names
        let mut labels = PrometheusLabelSettings::with_defaults();
        labels.budget_and_length.emit_input_sequence_length = emit_input_length;
        Self {
            exporter: PrometheusExporterSettings {
                prometheus_metrics_config: Vec::new(),
                prometheus_exclude_metrics: Vec::new(),
                prometheus_exclude_labels: Vec::new(),
                prometheus_latency_buckets: section.prometheus_latency_buckets.clone(),
                prometheus_emit_input_sequence_length_label: emit_input_length, // ast-grep-ignore: no-long-names
            },
            labels,
            limits: SeriesLimits::from(&config.sections.prometheus_bounded_series),
            budget_timeout: config
                .sections
                .prometheus_request_budget
                .per_request_timeout,
        }
    }
}

// litellm_logging's prometheus arm reuses the one PrometheusLogger, so every call gives the same hooks
pub(super) fn hooks(catalog: &CallbackLoggers) -> Option<Arc<PrometheusHooks>> {
    PrometheusHooks::shared(|| build(catalog))
        .inspect_err(|error| tracing::error!("{INIT_ERROR}: {error}"))
        .ok()
}

fn build(catalog: &CallbackLoggers) -> Result<PrometheusHooks, PrometheusExporterError> {
    let ports = &catalog.ports.prometheus;
    let settings = PrometheusHookSettings {
        labels: catalog.prometheus.labels.clone(),
        end_user: EndUserCostTrackingSettings::default(),
        tags: TagConfig::default(),
        limits: catalog.prometheus.limits,
    };
    let collectors = Arc::new(PrometheusCollectors::register(
        &catalog.prometheus.exporter,
        &settings.labels,
        &ports.registry,
    )?);
    let port = Arc::new(BudgetLookupPort::new(
        Arc::clone(&ports.budget),
        Arc::clone(&collectors),
        settings.labels.clone(),
        settings.limits,
        settings.end_user,
    ));
    let gauges = budget_gauges(collectors.as_ref());
    let timeout = catalog.prometheus.budget_timeout;
    let budget = RemainingBudgetFanOut::new(Arc::clone(&port), timeout, &gauges);
    // the ports read the router per call, so a router installed after startup is the one they answer for
    let router_usage: Arc<dyn RemainingModelGroupUsage> =
        Arc::<LiveRouterPorts>::clone(&ports.router);
    let requested: Arc<dyn RequestedModelCatalog + Send + Sync> =
        Arc::<LiveRouterPorts>::clone(&ports.router);
    let hook_ports = PrometheusHookPorts {
        router_usage: Some(router_usage),
        requested_models: Some(requested),
        model_cost: Arc::clone(&ports.model_cost),
    };
    Ok(PrometheusHooks::new(
        collectors, settings, hook_ports, budget, port,
    ))
}
