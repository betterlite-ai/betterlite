use std::str;

use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderName};
use reqwest::{Method, Url};
use secrecy::ExposeSecret as _;

use super::ProxiedClient;
use super::outbound::{OutboundRequest, RequestBody};
use super::transport_error::TransportError;

#[derive(Debug, thiserror::Error)]
pub enum ModelInfoFetchError {
    #[error("invalid model metadata URL")]
    Url(#[from] url::ParseError),
    #[error("invalid model metadata header name {name}")]
    HeaderName {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

fn request_headers(request: &ModelInfoRequest) -> Result<HeaderMap, ModelInfoFetchError> {
    let mut headers = HeaderMap::new();
    for (name, secret) in &request.headers {
        // ModelInfoRequest also carries mixed-case names such as Authorization.
        let key = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            ModelInfoFetchError::HeaderName {
                name: (*name).to_owned(),
                source,
            }
        })?;
        let mut value = HeaderValue::from_str(secret.expose_secret()).map_err(|source| {
            TransportError::InvalidHeader {
                name: (*name).to_owned(),
                source,
            }
        })?;
        value.set_sensitive(true);
        headers.append(key, value);
    }
    Ok(headers)
}

impl ModelInfoClient for ProxiedClient {
    type Error = ModelInfoFetchError;

    async fn get(&self, request: &ModelInfoRequest) -> Result<FetchResponse, Self::Error> {
        let outbound = OutboundRequest {
            method: Method::GET,
            url: Url::parse(&request.url)?,
            query: Vec::new(),
            headers: request_headers(request)?,
            body: RequestBody::Empty,
            deadline: request.timeout,
        };
        let response = self
            .send_following(outbound)
            .await?
            .buffered(self.limits.body_bytes)
            .await?;
        let pairs = response
            .headers
            .iter()
            .filter_map(|(name, value)| {
                let text = str::from_utf8(value.as_bytes()).ok()?;
                Some((name.to_string(), text.to_owned()))
            })
            .collect();
        Ok(FetchResponse::new(response.status, pairs, response.body))
    }
}

mod tests;
