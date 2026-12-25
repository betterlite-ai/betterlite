use std::collections::BTreeMap;
use std::error::Error;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use url::Url;

// httpx's get on the upstream's /files route through the server's pooled client; only the status is read
pub(super) struct FilesGetter {
    pub(super) client: ProxiedClient,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProbeError {
    #[error("the files probe request cannot be built")]
    Request(#[source] Box<dyn Error + Send + Sync>),
    #[error(transparent)]
    Transport(#[from] Box<TransportError>),
}

// the GET httpx builds from the probe URL, its headers and its timeout
fn outbound(
    url: &str,
    headers: Option<&BTreeMap<String, String>>,
    timeout_seconds: f64,
) -> Result<OutboundRequest, Box<dyn Error + Send + Sync>> {
    let mut wire = HeaderMap::new();
    for (name, value) in headers.into_iter().flatten() {
        wire.insert(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        );
    }
    Ok(OutboundRequest {
        method: Method::GET,
        url: Url::parse(url)?,
        query: Vec::new(),
        headers: wire,
        body: RequestBody::Empty,
        deadline: Duration::try_from_secs_f64(timeout_seconds)?,
    })
}

#[async_trait]
impl HttpGetter for FilesGetter {
    type Error = ProbeError;

    async fn get(
        &self,
        url: &str,
        headers: Option<&BTreeMap<String, String>>,
        timeout_seconds: f64,
    ) -> Result<u16, ProbeError> {
        let request = outbound(url, headers, timeout_seconds).map_err(ProbeError::Request)?;
        let answer = self.client.send(request).await.map_err(Box::new)?;
        Ok(answer.response.status().as_u16())
    }
}
