mod tests;

use std::future::Future;
use std::str;
use std::time::Duration;

use betterlite_http::proxy::outbound::{
    OutboundRequest as ClientRequest, RequestBody as ClientBody,
};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::SystemResolver;
use futures_util::TryFutureExt as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use tokio::time::timeout;

use super::transport::{
    HttpMethod, HttpReply, OutboundHttp, OutboundRequest, RequestBody, TransportFailure,
    ValidatedDestination,
};

// httpx sends a text body as raw content, and the proxy client names a content type for every raw body
const TEXT_BODY: &str = "text/plain; charset=utf-8";

pub struct UserUrlTransport {
    pub fetcher: UserUrlFetcher<SystemResolver>,
    pub client: ProxiedClient,
}

impl OutboundHttp for UserUrlTransport {
    fn user_url_validation(&self) -> bool {
        self.fetcher
            .validator
            .validation_on(self.fetcher.validation)
    }

    async fn validate_url(&self, url: &str) -> Result<ValidatedDestination, TransportFailure> {
        let pinned = self.fetcher.validator.validate_url(url).await;
        pinned
            .map_err(user_url_failure)
            .map(|validated| ValidatedDestination {
                url: validated.url,
                host_header: validated.host_header,
            })
    }

    async fn safe_get(&self, request: OutboundRequest) -> Result<HttpReply, TransportFailure> {
        let headers = header_map(&request.headers)?;
        let fetched = self.fetcher.fetch(&self.client, &request.url, &headers);
        self.read_within(request.timeout, fetched.map_err(user_url_failure))
            .await
    }

    async fn send(&self, request: OutboundRequest) -> Result<HttpReply, TransportFailure> {
        let (deadline, follow) = (request.timeout, request.follow_redirects);
        let outbound = client_request(request)?;
        self.read_within(deadline, dispatch(&self.client, outbound, follow))
            .await
    }
}

impl UserUrlTransport {
    // the request's own timeout bounds the whole exchange, body included, as httpx's timeout does
    async fn read_within<F>(
        &self,
        deadline: Duration,
        response: F,
    ) -> Result<HttpReply, TransportFailure>
    where
        F: Future<Output = Result<StreamResponse, TransportFailure>>,
    {
        let exchange = async { read_reply(response.await?, self.client.limits.body_bytes).await };
        timeout(deadline, exchange)
            .await
            .map_err(|_elapsed| TransportFailure::TimedOut)?
    }
}

async fn dispatch(
    client: &ProxiedClient,
    outbound: ClientRequest,
    follow: bool,
) -> Result<StreamResponse, TransportFailure> {
    let response = if follow {
        client.send_following(outbound).await
    } else {
        client.send(outbound).await
    };
    response.map_err(|error| transport_failure(&error))
}

fn client_request(request: OutboundRequest) -> Result<ClientRequest, TransportFailure> {
    let url = Url::parse(&request.url).map_err(|error| TransportFailure::Failed {
        message: error.to_string(),
    })?;
    let body = match request.body {
        RequestBody::Empty => ClientBody::Empty,
        RequestBody::Json(fields) => {
            ClientBody::Json(serde_json::to_vec(&fields).map_err(|error| {
                TransportFailure::Failed {
                    message: error.to_string(),
                }
            })?)
        }
        RequestBody::Text(text) => ClientBody::Bytes {
            content_type: HeaderValue::from_static(TEXT_BODY),
            data: text.into_bytes(),
        },
    };
    let method = match request.method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
        HttpMethod::Put => Method::PUT,
        HttpMethod::Delete => Method::DELETE,
        HttpMethod::Patch => Method::PATCH,
    };
    Ok(ClientRequest {
        method,
        url,
        query: Vec::new(),
        headers: header_map(&request.headers)?,
        body,
        deadline: request.timeout,
    })
}

fn header_map(headers: &[(String, String)]) -> Result<HeaderMap, TransportFailure> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header =
            HeaderName::from_bytes(name.as_bytes()).map_err(|error| TransportFailure::Failed {
                message: error.to_string(),
            })?;
        let content = HeaderValue::from_str(value).map_err(|error| TransportFailure::Failed {
            message: error.to_string(),
        })?;
        map.append(header, content);
    }
    Ok(map)
}

async fn read_reply(response: StreamResponse, limit: usize) -> Result<HttpReply, TransportFailure> {
    let buffered = response
        .buffered(limit)
        .await
        .map_err(|error| transport_failure(&error))?;
    let mut headers = Vec::with_capacity(buffered.headers.len());
    for (name, value) in &buffered.headers {
        let text = str::from_utf8(value.as_bytes()).map_err(|error| TransportFailure::Failed {
            message: format!("the {name} response header is not UTF-8: {error}"),
        })?;
        headers.push((name.as_str().to_owned(), text.to_owned()));
    }
    let body = String::from_utf8(buffered.body).map_err(|error| TransportFailure::Failed {
        message: format!("the response body is not UTF-8: {error}"),
    })?;
    Ok(HttpReply {
        status: buffered.status,
        headers,
        body,
    })
}

// LiteLLM words an SSRFError as a blocked URL; every other failure of the fetch is a failed request
fn user_url_failure(error: UserUrlError) -> TransportFailure {
    match error {
        UserUrlError::Ssrf(refused) => TransportFailure::Refused {
            message: refused.to_string(),
        },
        UserUrlError::Transport(source) => transport_failure(&source),
        other @ (UserUrlError::Parse(_)
        | UserUrlError::InvalidUrl(_)
        | UserUrlError::LocationHeader(_)
        | UserUrlError::Unrequestable { .. }
        | UserUrlError::TooManyRedirects) => TransportFailure::Failed {
            message: other.to_string(),
        },
    }
}

fn transport_failure(error: &TransportError) -> TransportFailure {
    if matches!(
        error,
        TransportError::ConnectTimeout(_) | TransportError::Deadline(_)
    ) {
        return TransportFailure::TimedOut;
    }
    TransportFailure::Failed {
        message: error.to_string(),
    }
}
