use std::future::Future;
use std::io;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_prompts::gitlab_client::auth::RequestHeader;
use betterlite_prompts::gitlab_client::transport::{GitLabResponse, GitLabTransport};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use secrecy::ExposeSecret as _;
use url::Url;

// GitLabClient's HTTPHandler falls back to LiteLLM's 600 second timeout
const FETCH_DEADLINE: Duration = Duration::from_secs(600);

// GitLabClient's HTTPHandler on the server's shared outbound client
pub struct SharedGitLabTransport {
    pub client: ProxiedClient,
}

impl GitLabTransport for SharedGitLabTransport {
    fn get(
        &self,
        url: &str,
        headers: &[RequestHeader],
        max_body_bytes: usize,
    ) -> impl Future<Output = Result<GitLabResponse, io::Error>> + Send {
        let request = outbound(url, headers);
        async move {
            let response = self
                .client
                .send(request?)
                .await
                .map_err(io::Error::other)?
                .buffered(max_body_bytes)
                .await
                .map_err(io::Error::other)?;
            Ok(GitLabResponse {
                status: response.status,
                body: response.body,
            })
        }
    }
}

fn outbound(url: &str, headers: &[RequestHeader]) -> Result<OutboundRequest, io::Error> {
    let mut map = HeaderMap::new();
    for header in headers {
        let name = HeaderName::from_bytes(header.name.as_bytes()).map_err(io::Error::other)?;
        let mut value =
            HeaderValue::try_from(header.value.expose_secret()).map_err(io::Error::other)?;
        value.set_sensitive(true);
        map.insert(name, value);
    }
    Ok(OutboundRequest {
        method: Method::GET,
        url: Url::parse(url).map_err(io::Error::other)?,
        query: Vec::new(),
        headers: map,
        body: RequestBody::Empty,
        deadline: FETCH_DEADLINE,
    })
}
