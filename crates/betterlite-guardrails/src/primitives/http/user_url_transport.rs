mod tests;

use std::future::Future;
use std::str;

use betterlite_http::proxy::outbound::{
    OutboundRequest as ClientRequest, RequestBody as ClientBody,
};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::SystemResolver;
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
        self.fetcher.validation
    }

    fn validate_url(
        &self,
        url: &str,
    ) -> impl Future<Output = Result<ValidatedDestination, TransportFailure>> + Send {
        async move {
            let validated = self
                .fetcher
                .validator
                .validate_url(url)
                .await
                .map_err(user_url_failure)?;
            Ok(ValidatedDestination {
                url: validated.url,
                host_header: validated.host_header,
            })
        }
    }

    fn safe_get(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<HttpReply, TransportFailure>> + Send {
        async move {
            let headers = header_map(&request.headers)?;
            let exchange = async {
                let response = self
                    .fetcher
                    .fetch(&self.client, &request.url, &headers)
                    .await
                    .map_err(user_url_failure)?;
                read_reply(response, self.client.limits.body_bytes).await
            };
            timeout(request.timeout, exchange)
                .await
                .map_err(|_elapsed| TransportFailure::TimedOut)?
        }
    }

    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<HttpReply, TransportFailure>> + Send {
        async move {
            let deadline = request.timeout;
            let follow = request.follow_redirects;
            let outbound = client_request(request)?;
            let exchange = async {
                let response = if follow {
                    self.client.send_following(outbound).await
                } else {
                    self.client.send(outbound).await
                };
                read_reply(
                    response.map_err(transport_failure)?,
                    self.client.limits.body_bytes,
                )
                .await
            };
            timeout(deadline, exchange)
                .await
                .map_err(|_elapsed| TransportFailure::TimedOut)?
        }
    }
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
    let buffered = response.buffered(limit).await.map_err(transport_failure)?;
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
        UserUrlError::Transport(source) => transport_failure(source),
        other @ (UserUrlError::Parse(_)
        | UserUrlError::InvalidUrl(_)
        | UserUrlError::LocationHeader(_)
        | UserUrlError::Unrequestable { .. }
        | UserUrlError::TooManyRedirects) => TransportFailure::Failed {
            message: other.to_string(),
        },
    }
}

fn transport_failure(error: TransportError) -> TransportFailure {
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
