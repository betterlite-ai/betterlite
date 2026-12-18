use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_env::EnvError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::fetch_policy::client::{
    CatalogClient, CatalogClientError, CatalogRequest, FetchErrorKind,
};
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::fetch_policy::retry::CatalogSleeper;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use secrecy::ExposeSecret as _;
use tokio::time::sleep;
use url::Url;

// One outbound call path for the cost map fetch and the Hugging Face config lookup, both reused from betterlite-http.
#[derive(Clone)]
pub struct HttpFetch {
    client: ProxiedClient,
}

impl HttpFetch {
    pub fn new(environment: &BTreeMap<String, String>) -> Result<Self, FetchError> {
        Self::with_proxy_trust(ProxyTrust::default(), environment)
    }

    pub fn with_proxy_trust(
        trust: ProxyTrust,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, FetchError> {
        let policy = ProxyPolicy::resolve(&trust, environment)
            .map_err(|source| FetchError::Proxy { source })?;
        let client = ProxiedClient::outbound(&Arc::new(policy))
            .map_err(|source| FetchError::Client { source })?;
        Ok(Self { client })
    }

    async fn send(
        &self,
        url: &str,
        timeout: Duration,
        headers: HeaderMap,
    ) -> Result<FetchResponse, FetchError> {
        let parsed = Url::parse(url).map_err(FetchError::InvalidUrl)?;
        let request = OutboundRequest {
            method: Method::GET,
            url: parsed,
            query: Vec::new(),
            headers,
            body: RequestBody::Empty,
            deadline: timeout,
        };
        let response = self
            .client
            .send_buffered(request)
            .await
            .map_err(FetchError::Transport)?;
        Ok(FetchResponse::new(
            response.status,
            header_pairs(&response.headers),
            response.body,
        ))
    }
}

#[must_use]
pub fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("the proxy environment could not be read: {source}")]
    Proxy {
        #[source]
        source: EnvError,
    },
    #[error("the outbound http client could not be built: {source}")]
    Client {
        #[source]
        source: HttpError,
    },
    #[error("the URL {0} is not valid")]
    InvalidUrl(#[source] url::ParseError),
    #[error("the request failed: {0}")]
    Transport(#[source] TransportError),
    #[error("a header name is not valid: {0}")]
    HeaderName(#[source] InvalidHeaderName),
    #[error("a header value is not valid: {0}")]
    HeaderValue(#[source] InvalidHeaderValue),
    #[error("no blocking HTTP client is available")]
    Blocking,
}

impl CatalogClientError for FetchError {
    fn kind(&self) -> FetchErrorKind {
        match self {
            Self::InvalidUrl(_) => FetchErrorKind::InvalidUrl,
            Self::Proxy { .. }
            | Self::Client { .. }
            | Self::Transport(_)
            | Self::HeaderName(_)
            | Self::HeaderValue(_)
            | Self::Blocking => FetchErrorKind::Transport,
        }
    }
}

impl CatalogClient for HttpFetch {
    type Error = FetchError;

    // The reload entry points run inside the async runtime, so the blocking trait method is never used.
    fn get(&self, _request: &CatalogRequest) -> Result<FetchResponse, Self::Error> {
        Err(FetchError::Blocking)
    }

    fn get_async(
        &self,
        request: &CatalogRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        let client = self.clone();
        let url = request.url.clone();
        let timeout = request.timeout;
        async move { client.send(&url, timeout, HeaderMap::new()).await }
    }
}

impl ModelInfoClient for HttpFetch {
    type Error = FetchError;

    fn get(
        &self,
        request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        let client = self.clone();
        let url = request.url.clone();
        let timeout = request.timeout;
        let headers = request.headers.clone();
        async move {
            let mut map = HeaderMap::new();
            for (name, value) in &headers {
                let header_name =
                    HeaderName::from_bytes(name.as_bytes()).map_err(FetchError::HeaderName)?;
                let header_value = HeaderValue::from_str(value.expose_secret())
                    .map_err(FetchError::HeaderValue)?;
                map.insert(header_name, header_value);
            }
            client.send(&url, timeout, map).await
        }
    }
}

pub struct TokioSleep;

impl CatalogSleeper for TokioSleep {
    fn sleep(&self, seconds: Decimal) -> impl Future<Output = ()> + Send {
        let delay = Duration::try_from_secs_f64(seconds.to_f64().unwrap_or_default())
            .unwrap_or(Duration::ZERO);
        sleep(delay)
    }
}

mod tests;
