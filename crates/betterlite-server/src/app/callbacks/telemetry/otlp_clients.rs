use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_http::otlp_client::OtlpClient;
use betterlite_http::tls::websocket_client_config;
use betterlite_logging::otel::config::{OtlpHttpTls, Signal, resolve_otlp_http_tls};
use betterlite_logging::otel::plumbing::exporters::HttpClients;

use super::TelemetryError;

pub(super) fn http_clients(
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
