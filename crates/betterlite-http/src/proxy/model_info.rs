use std::str;
use std::time::Duration;

use super::ProxiedClient;
use super::outbound::{OutboundRequest, RequestBody};
use super::transport_error::TransportError;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::ollama_model_metadata::{OllamaTransport, ShowRequest, ShowResponse};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderName};
use reqwest::{Method, Url};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::task::block_in_place;

// litellm.request_timeout's default, the deadline the module-level client's metadata lookups run under
pub const MODEL_INFO_TIMEOUT: Duration = Duration::from_mins(100);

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
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
}

fn request_headers(
    entries: &[(&'static str, SecretString)],
) -> Result<HeaderMap, ModelInfoFetchError> {
    let mut headers = HeaderMap::new();
    for (name, secret) in entries {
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
            headers: request_headers(&request.headers)?,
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

impl OllamaTransport for ProxiedClient {
    type Error = ModelInfoFetchError;

    fn post_show(&self, request: &ShowRequest) -> Result<ShowResponse, Self::Error> {
        let outbound = OutboundRequest {
            method: Method::POST,
            url: Url::parse(&request.url)?,
            query: Vec::new(),
            headers: request_headers(&request.headers)?,
            body: RequestBody::Json(serde_json::to_vec(&request.body)?),
            deadline: MODEL_INFO_TIMEOUT,
        };
        let response = block_in_place(|| {
            Handle::current().block_on(async {
                self.send_following(outbound)
                    .await?
                    .buffered(self.limits.body_bytes)
                    .await
            })
        })?;
        Ok(ShowResponse {
            status: response.status,
            body: response.body,
        })
    }
}

mod tests;
