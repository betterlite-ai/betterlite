use betterlite_config::types::Config;
use betterlite_logging::otel::legacy_lifecycle::lifecycle::{
    LegacyLifecycle, LegacyLifecycleOptions,
};
use betterlite_logging::otel::legacy_metrics::{
    error::LegacyMetricsError, events::SemanticEventEmitter, filter::MetricFilterState,
    recorder::LegacyMetricRecorder,
};
use betterlite_logging::otel::legacy_policy::semconv_attrs::semconv_latest_experimental;
use betterlite_logging::otel::plumbing::events::SystemClock;
use betterlite_logging::otel_provider_assembly::legacy_otel_init::LegacyOtel;
use betterlite_logging::registry::catalog::otel::{
    attributes::AttributeSettings, env::logger_name,
};
use chrono::{Offset as _, Utc};
use opentelemetry::logs::LoggerProvider as _;
use std::collections::BTreeMap;
use std::sync::Arc;

// The catalog's plain() erases the lifecycle. Keep the same signal handles on the typed transport used by auth.
pub(super) fn lifecycle(
    mut otel: LegacyOtel,
    config: &Config,
    env: &BTreeMap<String, String>,
) -> Result<LegacyLifecycle, LegacyMetricsError> {
    let view = Arc::new(AttributeSettings::from_settings(
        &config.sections.otel_settings,
    ));
    let mut options = LegacyLifecycleOptions::default();
    if let Some(signal) = otel.metrics.take() {
        options.metrics = Some(LegacyMetricRecorder::new(
            signal.instruments,
            &otel.config,
            None,
            view,
            Utc.fix(),
        )?);
    } else {
        MetricFilterState::new(otel.config.attributes.clone(), None, view)?;
    }
    if let Some(provider) = &otel.logger_provider {
        options.events = Some(SemanticEventEmitter {
            event_logger: provider.logger(logger_name(env)),
            clock: Box::new(SystemClock),
            enable_events: otel.config.signals.enable_events,
            semconv_latest: semconv_latest_experimental(&otel.config),
        });
    }
    Ok(LegacyLifecycle::from_otel(otel, options))
}
