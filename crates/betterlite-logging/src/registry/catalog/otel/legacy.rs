use std::sync::Arc;

use chrono::{Offset as _, Utc};
use opentelemetry::logs::LoggerProvider as _;

use super::super::{CatalogError, CatalogInputs, CatalogSources};
use super::attributes::AttributeSettings;
use super::env;
use super::shared::SharedOtel;
use super::{build_v2, legacy_config, maybe};
use crate::callback_logger::CallbackLogger;
use crate::logging_privacy::PrivacySource;
use crate::otel::legacy_exporters::tracer_cache::MAX_DYNAMIC_TRACER_PROVIDERS;
use crate::otel::legacy_lifecycle::lifecycle::{LegacyLifecycle, LegacyLifecycleOptions};
use crate::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use crate::otel::legacy_metrics::events::SemanticEventEmitter;
use crate::otel::legacy_metrics::filter::{CallbackSettingsView, MetricFilterState};
use crate::otel::legacy_metrics::recorder::LegacyMetricRecorder;
use crate::otel::legacy_policy::config::OpenTelemetryConfig;
use crate::otel::legacy_policy::semconv_attrs::semconv_latest_experimental;
use crate::otel::logger_runtime::LoggerRuntime;
use crate::otel::plumbing::events::SystemClock;
use crate::otel_provider_assembly::legacy_otel_init::{
    InjectedProviders, LegacyOtel, LegacyOtelEnvironment, LegacyOtelInit, MetadataKeyOverrides,
    init_legacy_otel,
};

// A legacy logger part-way through construction: the provider side is built, the lifecycle is not.
pub struct Prepared<'shared> {
    pub(crate) otel: LegacyOtel,
    pub(crate) view: Arc<dyn CallbackSettingsView>,
    pub(crate) shared: &'shared SharedOtel,
    pub(crate) privacy: Arc<dyn PrivacySource>,
}

// B3868's init, after the metric filter this config names has been validated (opentelemetry.py 395-415).
pub fn prepare<'shared, 'inputs, Sources>(
    sources: Sources,
    shared: &'shared SharedOtel,
    config: OpenTelemetryConfig,
    callback_name: Option<&str>,
) -> Result<Prepared<'shared>, CatalogError>
where
    CatalogSources<&'inputs CatalogInputs>: From<Sources>,
{
    let CatalogSources { inputs, privacy } =
        CatalogSources::<&'inputs CatalogInputs>::from(sources);
    let view: Arc<dyn CallbackSettingsView> = Arc::new(AttributeSettings::from_settings(
        &inputs.config.sections.otel_settings,
    ));
    MetricFilterState::new(
        config.attributes.clone(),
        callback_name.map(str::to_owned),
        Arc::clone(&view),
    )
    .map_err(|source| CatalogError::Init {
        message: source.to_string(),
    })?;
    let clients = shared.clients(inputs)?;
    let environment = LegacyOtelEnvironment {
        env: &shared.env,
        clients,
        shared_exporter: shared.shared_exporter.clone(),
        globals: &shared.globals,
        proxy: Some(&shared.proxy),
    };
    let init = LegacyOtelInit {
        config: Some(config),
        callback_name: callback_name.map(str::to_owned),
        overrides: MetadataKeyOverrides::default(),
        injected: InjectedProviders::default(),
        max_dynamic_tracer_providers: MAX_DYNAMIC_TRACER_PROVIDERS,
    };
    let otel = init_legacy_otel(init, &environment).map_err(|source| CatalogError::Init {
        message: source.to_string(),
    })?;
    Ok(Prepared {
        otel,
        view,
        shared,
        privacy,
    })
}

// B3910 builds the config and the LegacyOtel itself; it gets the same filter and the same lifecycle.
pub fn complete(
    inputs: &CatalogInputs,
    shared: &SharedOtel,
    otel: LegacyOtel,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    let view: Arc<dyn CallbackSettingsView> = Arc::new(AttributeSettings::from_settings(
        &inputs.config.sections.otel_settings,
    ));
    MetricFilterState::new(
        otel.config.attributes.clone(),
        otel.callback_name.clone(),
        Arc::clone(&view),
    )
    .map_err(|source| CatalogError::Init {
        message: source.to_string(),
    })?;
    plain(Prepared {
        otel,
        view,
        shared,
        privacy: Arc::new(inputs.config.sections.logging_privacy),
    })
}

impl Prepared<'_> {
    // the metric recorder and the semantic event emitter the lifecycle options carry, from this logger's providers
    pub fn options(&mut self) -> Result<LegacyLifecycleOptions, CatalogError> {
        let mut options = LegacyLifecycleOptions::default();
        if let Some(signal) = self.otel.metrics.take() {
            let recorder = LegacyMetricRecorder::new(
                signal.instruments,
                &self.otel.config,
                self.otel.callback_name.clone(),
                Arc::clone(&self.view),
                // the V2 constructor takes its utc_offset the same way, so a legacy metric uses UTC
                Utc.fix(),
            )
            .map_err(|source| CatalogError::Init {
                message: source.to_string(),
            })?;
            self.shared.keep(Some(signal.meter_provider), None);
            options.metrics = Some(recorder);
        }
        if let Some(provider) = self.otel.logger_provider.take() {
            let event_logger = provider.logger(env::logger_name(&self.shared.env));
            self.shared.keep(None, Some(provider));
            options.events = Some(SemanticEventEmitter {
                event_logger,
                clock: Box::new(SystemClock),
                enable_events: self.otel.config.signals.enable_events,
                semconv_latest: semconv_latest_experimental(&self.otel.config),
            });
        }
        Ok(options)
    }
}

pub(crate) fn build(
    sources: CatalogSources<&CatalogInputs>,
    runtime: Option<&LoggerRuntime>,
    shared: &SharedOtel,
    in_memory: &mut Vec<Arc<dyn CallbackLogger>>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    if maybe::v2_enabled(sources.inputs)? {
        return build_v2(sources.inputs, runtime, in_memory);
    }
    let config = legacy_config(sources.inputs, shared);
    plain(prepare(sources, shared, config, None)?)
}

// The plain legacy lifecycle: these arms add no dynamic hooks to the OpenTelemetry it wraps.
pub fn plain(mut prepared: Prepared<'_>) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    let options = prepared.options()?;
    let lifecycle = LegacyLifecycle::from_otel(prepared.otel, options);
    Ok(Arc::new(LegacyOtelLogger::new(
        Arc::new(lifecycle),
        prepared.privacy,
    )))
}
