use std::future::Future;
use std::io;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::generic_prompt_api::request::{
    PromptApiRequest, PromptApiResponse, PromptApiTransport,
};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use secrecy::ExposeSecret as _;
use url::Url;

// a prompt template is text, so a body past this size is not one
const MAX_PROMPT_BYTES: usize = 4_194_304;

// generic_prompt_management's httpx client on the server's shared outbound client
pub struct GenericPromptTransport {
    pub client: ProxiedClient,
}

impl PromptApiTransport for GenericPromptTransport {
    type Error = io::Error;

    // the server has no blocking client, and no proxy route runs the generic manager's sync fetch
    fn get(&self, _request: &PromptApiRequest) -> Result<PromptApiResponse, io::Error> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the generic prompt API is only fetched asynchronously",
        ))
    }

    fn get_async(
        &self,
        request: &PromptApiRequest,
    ) -> impl Future<Output = Result<PromptApiResponse, io::Error>> + Send {
        let outbound = outbound(request);
        async move {
            let response = self
                .client
                .send(outbound?)
                .await
                .map_err(io::Error::other)?
                .buffered(MAX_PROMPT_BYTES)
                .await
                .map_err(io::Error::other)?;
            Ok(PromptApiResponse {
                status: response.status,
                body: response.body,
            })
        }
    }
}

pub(super) fn outbound(request: &PromptApiRequest) -> Result<OutboundRequest, io::Error> {
    let mut headers = HeaderMap::new();
    for (name, secret) in &request.headers {
        let mut value = HeaderValue::try_from(secret.expose_secret()).map_err(io::Error::other)?;
        value.set_sensitive(true);
        let header = HeaderName::from_bytes(name.as_bytes()).map_err(io::Error::other)?;
        headers.insert(header, value);
    }
    Ok(OutboundRequest {
        method: Method::GET,
        url: Url::parse(&request.url).map_err(io::Error::other)?,
        query: request.query.clone(),
        headers,
        body: RequestBody::Empty,
        deadline: request.timeout,
    })
}
