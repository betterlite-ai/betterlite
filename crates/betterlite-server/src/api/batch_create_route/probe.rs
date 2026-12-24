use std::collections::BTreeMap;
use std::time::{Duration, TryFromFloatSecsError};

use async_trait::async_trait;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use url::Url;

// httpx's get on the upstream's /files route through the server's pooled client; only the status is read
pub(super) struct FilesGetter {
    pub(super) client: ProxiedClient,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProbeError {
    #[error("the files probe URL is not valid")]
    Url(#[from] url::ParseError),
    #[error("the files probe header name is not valid")]
    Name(#[from] InvalidHeaderName),
    #[error("the files probe header value is not valid")]
    Value(#[from] InvalidHeaderValue),
    #[error("the files probe timeout is not a duration")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Transport(#[from] Box<TransportError>),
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
        let mut wire = HeaderMap::new();
        for (name, value) in headers.into_iter().flatten() {
            wire.insert(
                HeaderName::from_bytes(name.as_bytes())?,
                HeaderValue::from_str(value)?,
            );
        }
        let request = OutboundRequest {
            method: Method::GET,
            url: Url::parse(url)?,
            query: Vec::new(),
            headers: wire,
            body: RequestBody::Empty,
            deadline: Duration::try_from_secs_f64(timeout_seconds)?,
        };
        let answer = self.client.send(request).await.map_err(Box::new)?;
        Ok(answer.response.status().as_u16())
    }
}
