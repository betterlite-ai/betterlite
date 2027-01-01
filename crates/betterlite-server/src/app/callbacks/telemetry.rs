mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::otel_settings::FeatureFlag;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::normalize::{NormalizeError, Normalizer};
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream,
};
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::tool_permission_responses::stream_assembly::assemble_anthropic_chat;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_http::otlp_client::{OtlpClient, OtlpClientError};
use betterlite_http::tls::{TlsError, websocket_client_config};
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::clickhouse::clickhouse_logging::settings::{
    ClickHouseSettings, ClickHouseSettingsError,
};
use betterlite_logging::otel::config::{
    OTelConfigError, OtlpHttpTls, Signal, resolve_otlp_http_tls,
};
use betterlite_logging::otel::content_projections::StreamOutputAssembler;
use betterlite_logging::otel::legacy_exporters::{
    error::LegacyExporterError, tracer_cache::MAX_DYNAMIC_TRACER_PROVIDERS,
};
use betterlite_logging::otel::legacy_lifecycle::lifecycle::{self, LegacyLifecycle};
use betterlite_logging::otel::legacy_policy::config::OpenTelemetryConfig;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_logging::otel::plumbing::exporters::HttpClients;
use betterlite_logging::otel::service::management::{
    ManagementPayload, async_management_failure_hook, async_management_success_hook,
};
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::span_error::ErrorInformationConfig;
use betterlite_logging::otel_provider_assembly::legacy_otel_init::{
    InjectedProviders, LegacyOtelEnvironment, LegacyOtelInit, MetadataKeyOverrides,
    init_legacy_otel,
};
use betterlite_logging::otel_provider_assembly::opentelemetry_legacy_provider::GlobalProviders;
use betterlite_logging::otel_provider_assembly::proxy_registry::ProxyRegistry;
use betterlite_logging::registry::catalog::otel::attributes;
use betterlite_server_ops::trace_lifecycle::spend_logger::ClickHouseSpendLoggers;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;
use futures_util::FutureExt as _;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use thiserror::Error;

use crate::management_payload::otel_span::ManagementSpanTransport;
use crate::server::logging_start::live_privacy;
use crate::state::shared::Shared;

pub fn spend_loggers(
    config: &Config,
    shared: &Shared,
    lens: LensAnalysis,
) -> Result<ClickHouseSpendLoggers, ClickHouseSettingsError> {
    Ok(ClickHouseSpendLoggers {
        settings: ClickHouseSettings::from_environment(&shared.environment)?,
        tasks: shared.http.tracker.clone(),
        lens,
        privacy: live_privacy(config, shared),
    })
}

#[derive(Debug, Error)]
pub enum TelemetryError {
    #[error("the management span normalizer could not be built: {0}")]
    Normalizer(#[source] NormalizeError),
    #[error("the legacy otel providers could not be built: {0}")]
    Init(#[source] LegacyExporterError),
    #[error("the otlp endpoint tls settings could not be resolved: {0}")]
    ResolveTls(#[source] OTelConfigError),
    #[error("the otlp client tls could not be configured: {0}")]
    Tls(#[source] TlsError),
    #[error("the otlp client could not be built: {0}")]
    Client(#[source] OtlpClientError),
}

// B3858's legacy management hooks behind B865's transport port
pub struct ManagementTelemetry {
    lifecycle: Arc<LegacyLifecycle>,
    error_info: ErrorInformationConfig,
}

#[async_trait]
impl ManagementSpanTransport for ManagementTelemetry {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        async_management_success_hook(&self.lifecycle, payload, parent_otel_span);
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        async_management_failure_hook(&self.lifecycle, payload, parent_otel_span, &self.error_info);
        Ok(())
    }
}

// B3842's switch, resolved once from the environment the server was started with
#[must_use]
pub fn otel_v2_enabled(environment: &BTreeMap<String, String>) -> bool {
    let mut flag = FeatureFlag::default();
    flag.enabled(environment).unwrap_or_else(|error| {
        tracing::warn!(%error, "LITELLM_OTEL_V2 is not a boolean; treating OTEL V2 as off");
        false
    })
}

pub(crate) fn management(
    config: &Config,
    shared: &Shared,
    enabled: bool,
) -> Option<Arc<ManagementTelemetry>> {
    management_transport(config, &shared.environment, &shared.client.policy, enabled)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the management span transport is unavailable");
            None
        })
}

// LiteLLM emits management spans only when its legacy otel logger exists, and never under V2
pub fn management_transport(
    config: &Config,
    environment: &BTreeMap<String, String>,
    policy: &Arc<ProxyPolicy>,
    otel_v2_enabled: bool,
) -> Result<Option<Arc<ManagementTelemetry>>, TelemetryError> {
    if otel_v2_enabled || !otel_listed(config) {
        return Ok(None);
    }
    let error_info = ErrorInformationConfig {
        normalizer: Normalizer::new().map_err(TelemetryError::Normalizer)?,
        redactor: None,
        log_client_error_tracebacks: false,
    };
    let lifecycle = build_lifecycle(config, environment, policy)?;
    Ok(Some(Arc::new(ManagementTelemetry {
        lifecycle: Arc::new(lifecycle),
        error_info,
    })))
}

pub(crate) fn otel_listed(config: &Config) -> bool {
    let settings = &config.sections.callback_settings;
    settings
        .callbacks
        .iter()
        .chain(settings.success_callback.iter())
        .chain(settings.failure_callback.iter())
        .any(|name| name == "otel")
}

fn build_lifecycle(
    config: &Config,
    environment: &BTreeMap<String, String>,
    policy: &Arc<ProxyPolicy>,
) -> Result<LegacyLifecycle, TelemetryError> {
    let mut otel_config = OpenTelemetryConfig::from_env(environment);
    otel_config.normalize(environment);
    otel_config.attributes = attributes::value(config.sections.otel_settings.attributes.as_ref());
    let globals = GlobalProviders::default();
    let proxy = ProxyRegistry::default();
    let otel_environment = LegacyOtelEnvironment {
        env: environment,
        clients: http_clients(config, environment, policy)?,
        shared_exporter: InMemorySpanExporter::default(),
        globals: &globals,
        proxy: Some(&proxy),
    };
    let init = LegacyOtelInit {
        config: Some(otel_config),
        callback_name: None,
        overrides: MetadataKeyOverrides::default(),
        injected: InjectedProviders::default(),
        max_dynamic_tracer_providers: MAX_DYNAMIC_TRACER_PROVIDERS,
    };
    let otel = init_legacy_otel(init, &otel_environment).map_err(TelemetryError::Init)?;
    let options = lifecycle::LegacyLifecycleOptions::default();
    Ok(LegacyLifecycle::from_otel(otel, options))
}

fn http_clients(
    config: &Config,
    environment: &BTreeMap<String, String>,
    policy: &Arc<ProxyPolicy>,
) -> Result<HttpClients, TelemetryError> {
    Ok(HttpClients {
        traces: exporter_client(config, environment, Signal::Traces, policy)?,
        metrics: exporter_client(config, environment, Signal::Metrics, policy)?,
        logs: exporter_client(config, environment, Signal::Logs, policy)?,
    })
}

fn exporter_client(
    config: &Config,
    environment: &BTreeMap<String, String>,
    signal: Signal,
    policy: &Arc<ProxyPolicy>,
) -> Result<Arc<OtlpClient>, TelemetryError> {
    let wire =
        resolve_otlp_http_tls(config, environment, signal).map_err(TelemetryError::ResolveTls)?;
    let verification = match wire {
        OtlpHttpTls::NoVerify => Verification::Disabled,
        OtlpHttpTls::CertificateFile(path) => Verification::CaFile(path),
        OtlpHttpTls::DefaultVerified => Verification::Enabled,
    };
    let tls = websocket_client_config(&verification).map_err(TelemetryError::Tls)?;
    OtlpClient::with_tls(tls, policy)
        .map(Arc::new)
        .map_err(TelemetryError::Client)
}

pub(crate) struct LangfuseStreamAssembler<I> {
    pub(crate) now: fn() -> i64,
    pub(crate) ids: I,
}

impl<I: IdSource> StreamOutputAssembler for LangfuseStreamAssembler<I> {
    fn assemble_sse(&self, frames: &[Vec<u8>]) -> Option<OtelModelValue> {
        let items: Vec<_> = frames.iter().cloned().map(StreamItem::Bytes).collect();
        let output = AnthropicOutput((self.now)(), &self.ids, Mutex::new(None));
        assemble_anthropic_sse_stream(&items, &output, false).now_or_never()??;
        output.2.into_inner().ok()?
    }

    fn assemble_chat(
        &self,
        chunks: &[OtelModelValue],
        messages: Option<&[OtelModelValue]>,
    ) -> Option<OtelModelValue> {
        let records: Vec<Chunk> = transcode(chunks).ok()?;
        let turns: Option<Vec<Message>> = transcode(&messages).ok()?;
        let counter = CollectedCounter::bundled()?;
        let request = Request {
            chunks: Some(&records),
            messages: turns.as_deref(),
            count_prompt_tokens: None,
            logging: None,
            costs: &NoCosts,
            counter: &counter,
            metadata: None,
            now: (self.now)(),
        };
        let hooks = silent_hooks().ok()?;
        let response = stream_chunk_builder(&request, &hooks)
            .now_or_never()?
            .ok()??;
        match response {
            Response::Chat(chat) => transcode(&chat).ok(),
            Response::Text(_) => None,
        }
    }
}

// ResponseRecord is a read-only projection, so keep the full chat output for the observation.
struct AnthropicOutput<'ids>(i64, &'ids dyn IdSource, Mutex<Option<OtelModelValue>>);

impl SseAssembler for AnthropicOutput<'_> {
    async fn assemble(&self, sse_stream: &str, _model: &str) -> Option<ResponseRecord> {
        let events = parsed_sse_events(sse_stream);
        let counter = CollectedCounter::bundled()?;
        let services = StreamServices {
            costs: &NoCosts,
            counter: &counter,
            redactor: silent_hooks().ok()?.redactor,
            ids: self.1,
            now: self.0,
        };
        let chat = assemble_anthropic_chat(&events, &services).await?;
        let record = transcode(&chat).ok()?;
        *self.2.lock().ok()? = Some(transcode(&chat).ok()?);
        Some(record)
    }
}
