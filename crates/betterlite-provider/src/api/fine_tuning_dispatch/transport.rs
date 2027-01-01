use std::future::Future;

use betterlite_config::proxy::ProxyRoute;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::read_bounded;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, merge_query};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, StreamResponse, UpstreamResponse};
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_http::user_url::redirect::{
    has_redirect_location, location, redirect_headers, redirect_url,
};
use betterlite_openai::request::is_credential_header;
use http::Method;
use http::header::{CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue, TRANSFER_ENCODING};
use url::Url;

use super::cookies::RedirectCookies;
use super::error::WireResponse;

const MAX_REDIRECTS: usize = 10;
const REDIRECT_BODY_BYTES: usize = 0x4000;

// The buffered Vertex transport discards the final request. Both paths need the method of the last hop.
pub(super) trait HopClient: Send + Sync {
    fn body_limit(&self) -> usize;
    fn hop(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<StreamResponse, TransportError>> + Send;
}

impl HopClient for ProxiedClient {
    fn body_limit(&self) -> usize {
        self.limits.body_bytes
    }

    async fn hop(&self, request: OutboundRequest) -> Result<StreamResponse, TransportError> {
        // The single-hop client checks HTTPX mounts only. A configured proxy must never fail open.
        let route = if self.network_mock {
            None
        } else {
            self.policy.route(&request.url)
        };
        match route {
            Some(ProxyRoute::Invalid { name }) => {
                let error = HttpError::InvalidProxyUrl { name: name.clone() };
                Err(TransportError::Rejected(error))
            }
            Some(ProxyRoute::Unsupported { scheme }) => {
                let error = HttpError::UnsupportedProxyScheme {
                    scheme: scheme.clone(),
                };
                Err(TransportError::Rejected(error))
            }
            None | Some(ProxyRoute::Forward(_)) => self.send(request).await,
        }
    }
}

// HTTPX preserves authorization on some upgrades. Provider credentials must stay on the original origin.
fn strip_credentials(headers: &mut HeaderMap) {
    let secrets: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            is_credential_header(name.as_str())
                || matches!(name.as_str(), "cookie2" | "www-authenticate")
                || headers.get_all(*name).iter().any(HeaderValue::is_sensitive)
        })
        .cloned()
        .collect();
    for name in secrets {
        headers.remove(name);
    }
}

fn redirect(
    request: &mut OutboundRequest,
    current: &HttpxUrl,
    destination: &str,
    status: u16,
) -> Result<HttpxUrl, TransportError> {
    let target =
        redirect_url(current, destination).map_err(|source| TransportError::RedirectTarget {
            source: Box::new(source),
        })?;
    match target.scheme.as_str() {
        "http" if current.scheme == "https" => return Err(TransportError::InsecureRedirect),
        "http" | "https" => {}
        _ => {
            return Err(TransportError::RedirectScheme {
                scheme: target.scheme.into_boxed_str(),
            });
        }
    }
    let url =
        Url::parse(&target.href()).map_err(|source| TransportError::RedirectUrl { source })?;
    if !target.userinfo.is_empty() || !url.username().is_empty() || url.password().is_some() {
        return Err(TransportError::RedirectUserinfo);
    }
    request.headers = redirect_headers(&request.headers, current, &target);
    if request.url.origin() != url.origin() {
        strip_credentials(&mut request.headers);
    }
    if matches!(status, 301..=303) && request.method == Method::POST {
        request.method = Method::GET;
        request.body = RequestBody::Empty;
        request.headers.remove(CONTENT_LENGTH);
        request.headers.remove(TRANSFER_ENCODING);
    }
    request.url = url;
    Ok(target)
}

// ProxiedClient::send_following returns the final URL but loses whether a redirect changed POST to GET.
pub(super) async fn follow<Client>(
    client: &Client,
    mut request: OutboundRequest,
    limit: usize,
    mut cookies: Option<RedirectCookies>,
) -> Result<(UpstreamResponse, WireResponse), TransportError>
where
    Client: HopClient,
{
    merge_query(&mut request.url, &request.query);
    request.query.clear();
    let mut current =
        HttpxUrl::parse(request.url.as_str()).map_err(|source| TransportError::RedirectTarget {
            source: Box::new(UserUrlError::InvalidUrl(source)),
        })?;
    let mut remaining = 0..MAX_REDIRECTS;
    loop {
        let mut stream = client.hop(request.clone()).await.map_err(without_url)?;
        let response = &mut stream.response;
        if has_redirect_location(response)
            && let Some(destination) = location(response.headers())
        {
            if remaining.next().is_none() {
                return Err(TransportError::TooManyRedirects {
                    limit: MAX_REDIRECTS,
                });
            }
            current = redirect(
                &mut request,
                &current,
                &destination,
                response.status().as_u16(),
            )?;
            if let Some(jar) = &mut cookies {
                jar.apply(response.headers(), response.url(), &mut request)?;
            }
            let _drained = read_bounded(response, REDIRECT_BODY_BYTES).await;
        } else {
            let answer = stream.buffered(limit).await.map_err(without_url)?;
            return Ok((answer, WireResponse::from(&request)));
        }
    }
}

// The source chain is visible in Debug, even when the outer error hides the signed URL.
fn without_url(error: TransportError) -> TransportError {
    match error {
        TransportError::Build(source) => TransportError::Build(source.without_url()),
        TransportError::Connect(source) => TransportError::Connect(source.without_url()),
        TransportError::ConnectTimeout(source) => {
            TransportError::ConnectTimeout(source.without_url())
        }
        TransportError::Deadline(source) => TransportError::Deadline(source.without_url()),
        TransportError::Request(source) => TransportError::Request(source.without_url()),
        TransportError::Body(source) => TransportError::Body(source.without_url()),
        TransportError::Rejected(cause) => TransportError::Rejected(strip_http_url(cause)),
        TransportError::HeadersTooLarge { .. }
        | TransportError::BodyTooLarge { .. }
        | TransportError::InvalidHeader { .. }
        | TransportError::MultipartContentType { .. }
        | TransportError::MultipartBoundaryHeader { .. }
        | TransportError::MultipartBoundary { .. }
        | TransportError::Mock(_)
        | TransportError::Closed
        | TransportError::DrainTimeout { .. }
        | TransportError::TooManyRedirects { .. }
        | TransportError::RedirectTarget { .. }
        | TransportError::RedirectUrl { .. }
        | TransportError::RedirectUserinfo
        | TransportError::RedirectScheme { .. }
        | TransportError::InsecureRedirect
        | TransportError::RedirectBody => error,
    }
}

fn strip_http_url(error: HttpError) -> HttpError {
    match error {
        HttpError::Client(source) => HttpError::Client(source.without_url()),
        HttpError::Request(source) => HttpError::Request(source.without_url()),
        HttpError::Required { .. }
        | HttpError::DotSegment { .. }
        | HttpError::UnsupportedProxyScheme { .. }
        | HttpError::InvalidProxyUrl { .. }
        | HttpError::Timeout
        | HttpError::TooLarge { .. } => error,
    }
}
