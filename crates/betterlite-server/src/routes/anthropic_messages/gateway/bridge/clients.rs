use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_call::records::MESSAGES_ENDPOINT;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use http::header::ACCEPT_ENCODING;
use http::{HeaderMap, HeaderValue};

const STREAM: &str = "stream";

// LiteLLM chooses HTTPX before negotiating a protocol with the provider.
pub(crate) fn uses_httpx(
    tls: &TlsPolicy,
    config: &Config,
    environment: &BTreeMap<String, String>,
) -> Result<bool, TlsPolicyError> {
    let toggle = "DISABLE_AIOHTTP_TRANSPORT";
    let disabled = config.sections.speech_call.disable_aiohttp_transport;
    Ok(tls.http2
        || disabled
        || betterlite_env::flag(toggle, environment.get(toggle).map_or("", String::as_str))?
            .unwrap_or(false))
}

pub(crate) fn install_stream_client(
    base: &ProxiedClient,
    tls: &TlsPolicy,
    clients: &mut BTreeMap<String, ProxiedClient>,
) -> Result<(), TlsError> {
    // Automatic decompression would erase the declared length before we can count DATA.
    let encodings = HeaderValue::from_static("gzip,deflate");
    let builder = apply_policy(base_builder(), tls)?
        .no_gzip()
        .no_deflate()
        .default_headers(HeaderMap::from_iter([(ACCEPT_ENCODING, encodings)]));
    let mut encoded = ProxiedClient::build(builder, &base.policy, base.limits)?;
    encoded.tracker = base.tracker.clone();
    // A deployment may have the endpoint as its ID. Its row variants are numeric, so the stream variant can coexist.
    let endpoint = clients
        .entry(MESSAGES_ENDPOINT.to_owned())
        .or_insert_with(|| base.clone());
    Arc::make_mut(&mut endpoint.deployments).insert(STREAM.to_owned(), encoded);
    Ok(())
}

pub(in super::super) fn stream_client(base: &ProxiedClient) -> &ProxiedClient {
    if base.network_mock {
        return base;
    }
    base.deployments
        .get(MESSAGES_ENDPOINT)
        .and_then(|endpoint| endpoint.deployments.get(STREAM))
        .unwrap_or(base)
}
