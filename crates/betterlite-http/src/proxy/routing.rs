use std::sync::Arc;

use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_config::sections::provider_url_destination::pattern::Scheme;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use reqwest::{ClientBuilder, Proxy, Url};
use secrecy::ExposeSecret as _;

use super::outbound::OutboundRequest;
use super::transport_error::TransportError;
use super::{ProxiedClient, UpstreamResponse, policy_builder};

// Even the shortest HTTP/1 field takes four bytes of the 64 KiB response head.
const EXCHANGE_HEADER_COUNT: usize = 0x4000;

#[derive(Clone, Copy)]
pub(super) enum Follow {
    Redirects,
    Never,
}

fn proxy_url(server: &ProxyServer, scheme: Scheme) -> String {
    let protocol = match scheme {
        Scheme::Http => "http",
        Scheme::Https => "https",
    };
    format!("{protocol}://{}:{}", server.host, server.port)
}

fn forward_proxy(policy: &Arc<ProxyPolicy>, server: &Arc<ProxyServer>, scheme: Scheme) -> Proxy {
    let target = proxy_url(server, scheme);
    let routing = Arc::clone(policy);
    let chosen = Arc::clone(server);
    let proxy = Proxy::custom(move |url| match routing.route(url) {
        Some(ProxyRoute::Forward(found)) if Arc::ptr_eq(found, &chosen) => Some(target.clone()),
        Some(
            ProxyRoute::Forward(_) | ProxyRoute::Unsupported { .. } | ProxyRoute::Invalid { .. },
        )
        | None => None,
    });
    // Only custom proxies let basic_auth encode the decoded credentials without a URL round trip.
    match &server.credentials {
        Some(credentials) => {
            proxy.basic_auth(&credentials.username, credentials.password.expose_secret())
        }
        None => proxy,
    }
}

fn exchange_proxy(client: &ProxiedClient, url: &Url) -> Result<Option<Proxy>, TransportError> {
    let routes = &client.policy.primary;
    let route = routes
        .get_key_value(url.scheme())
        .or_else(|| routes.get_key_value("all"))
        .or_else(|| client.policy.fallback.get_key_value(url.scheme()));
    // NO_PROXY can bypass even an invalid mount, so check rejection against the exchange URL.
    let Some((mount, ProxyRoute::Forward(server))) = route else {
        return client
            .rejected(url)
            .map_or(Ok(None), |error| Err(TransportError::Rejected(error)));
    };
    let mut proxy = forward_proxy(&client.policy, server, mount.scheme);
    if url.scheme() == "https" {
        proxy = proxy.headers(HeaderMap::from_iter([(
            ACCEPT,
            HeaderValue::from_static("*/*"),
        )]));
    }
    Ok(Some(proxy))
}

impl UpstreamResponse {
    pub async fn from_exchange(
        client: &ProxiedClient,
        builder: ClientBuilder,
        request: OutboundRequest,
    ) -> Result<Self, TransportError> {
        let proxy = exchange_proxy(client, &request.url)?;
        // Replace the provider's custom matchers and pool for each token grant.
        let mut configured = policy_builder(builder, &client.policy, client.limits)
            .no_proxy()
            .http1_only()
            .http1_max_headers(EXCHANGE_HEADER_COUNT)
            .gzip(true)
            .deflate(true);
        if let Some(selected) = proxy {
            configured = configured.proxy(selected);
        }
        let mut scoped = client.clone();
        scoped.client = configured.build().map_err(TransportError::Build)?;
        scoped.send_buffered(request).await
    }
}

// the policy's forward routes become reqwest proxies, and its warnings are logged once per client
pub(crate) fn with_forward_routes(
    builder: ClientBuilder,
    policy: &Arc<ProxyPolicy>,
) -> ClientBuilder {
    for warning in &policy.warnings {
        tracing::warn!(?warning, "proxy setting ignored");
    }
    let mut configured = builder;
    for (mount, route) in policy.primary.iter().chain(&policy.fallback) {
        if let ProxyRoute::Forward(server) = route {
            configured = configured.proxy(forward_proxy(policy, server, mount.scheme));
        }
    }
    configured
}
