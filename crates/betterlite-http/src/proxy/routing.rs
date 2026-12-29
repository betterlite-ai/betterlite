use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_config::sections::provider_url_destination::pattern::Scheme;
use http::Uri;
use reqwest::dns::{self, Addrs, Name, Resolving};
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use reqwest::{ClientBuilder, Proxy, Url};
use secrecy::ExposeSecret as _;
use url::Host;
use uuid::Uuid;

use super::outbound::OutboundRequest;
use super::transport_error::TransportError;
use super::{ProxiedClient, UpstreamResponse, policy_builder};
use crate::error::HttpError;
use crate::user_url::validate::{Resolve, SystemResolver};

// Even the shortest HTTP/1 field takes four bytes of the 64 KiB response head.
const EXCHANGE_HEADER_COUNT: usize = 0x4000;

#[derive(Clone, Copy)]
pub(super) enum Follow {
    Redirects,
    Never,
}

type Aliases = BTreeMap<String, (String, u16)>;

struct ProxyDns<Resolver> {
    aliases: Aliases,
    resolver: Arc<Resolver>,
}

impl<Resolver: Resolve + 'static> dns::Resolve for ProxyDns<Resolver> {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = Arc::clone(&self.resolver);
        let (host, port) = self
            .aliases
            .get(name.as_str())
            .cloned()
            .unwrap_or_else(|| (name.as_str().to_owned(), 0));
        Box::pin(async move {
            let addresses = resolver.resolve(&host, port).await?;
            let result: Addrs = Box::new(addresses.into_iter());
            Ok(result)
        })
    }
}

fn proxy_url(server: &ProxyServer, scheme: Scheme, aliases: &mut Aliases) -> Option<String> {
    let protocol = match scheme {
        Scheme::Http => "http",
        Scheme::Https => "https",
    };
    // Both reqwest's URL parser and hyper's authority parser must accept the proxy.
    let host = server.host.as_str();
    let target = format!("{protocol}://{host}:{}/", server.port);
    target.parse::<Uri>().ok()?;
    if let Ok(url) = Url::parse(&target)
        && (url.host_str() == Some(host) || matches!(url.host(), Some(Host::Ipv6(_))))
    {
        return Some(target);
    }
    // A DNS alias can preserve raw TCP routing, but would change the TLS verification identity.
    if scheme == Scheme::Https {
        return None;
    }
    let alias = format!("{}.invalid", Uuid::new_v4());
    let raw = host.trim_matches(['[', ']']).to_owned();
    aliases.insert(alias.clone(), (raw, server.port));
    Some(format!("http://{alias}:{}", server.port))
}

fn forward_proxy(policy: &Arc<ProxyPolicy>, server: &Arc<ProxyServer>, target: String) -> Proxy {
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

fn exchange_proxy(
    client: &ProxiedClient,
    url: &Url,
    aliases: &mut Aliases,
) -> Result<Option<Proxy>, TransportError> {
    if client.policy.route(url).is_none() {
        return Ok(None);
    }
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
    let target = proxy_url(server, mount.scheme, aliases).ok_or_else(|| {
        TransportError::Rejected(HttpError::InvalidProxyUrl {
            name: mount.target.clone(),
        })
    })?;
    let mut proxy = forward_proxy(&client.policy, server, target);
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
        // Replace the provider's custom matchers and pool for each token grant.
        let configured = policy_builder(builder, &client.policy, client.limits)
            .no_proxy()
            .http1_only()
            .http1_max_headers(EXCHANGE_HEADER_COUNT)
            .gzip(true)
            .deflate(true);
        exchange_with_dns(client, configured, request, SystemResolver).await
    }
}

pub(super) async fn exchange_with_dns<Resolver: Resolve + 'static>(
    client: &ProxiedClient,
    mut builder: ClientBuilder,
    request: OutboundRequest,
    resolver: Resolver,
) -> Result<UpstreamResponse, TransportError> {
    let mut aliases = Aliases::new();
    if let Some(selected) = exchange_proxy(client, &request.url, &mut aliases)? {
        builder = builder.proxy(selected);
    }
    if !aliases.is_empty() {
        builder = builder.dns_resolver(ProxyDns {
            aliases,
            resolver: Arc::new(resolver),
        });
    }
    let mut scoped = client.clone();
    scoped.client = builder.build().map_err(TransportError::Build)?;
    scoped.send_buffered(request).await
}

// the policy's forward routes become reqwest proxies, and its warnings are logged once per client
pub(crate) fn with_forward_routes(
    builder: ClientBuilder,
    policy: &Arc<ProxyPolicy>,
) -> ClientBuilder {
    for warning in &policy.warnings {
        tracing::warn!(?warning, "proxy setting ignored");
    }
    if policy.primary.is_empty() && policy.fallback.is_empty() {
        return builder;
    }
    let mut configured = builder;
    let mut aliases = Aliases::new();
    for (mount, route) in policy.primary.iter().chain(&policy.fallback) {
        if let ProxyRoute::Forward(server) = route
            && let Some(target) = proxy_url(server, mount.scheme, &mut aliases)
        {
            configured = configured.proxy(forward_proxy(policy, server, target));
        }
    }
    if !aliases.is_empty() {
        configured = configured.dns_resolver(ProxyDns {
            aliases,
            resolver: Arc::new(SystemResolver),
        });
    }
    // A custom matcher cannot return an error. Refuse unmatched proxy routes locally before TCP.
    let routing = Arc::clone(policy);
    let reject = Proxy::custom(move |url| routing.route(url).map(|_| "http://rejected.invalid"));
    configured
        .resolve_to_addrs("rejected.invalid", &[])
        .proxy(reject)
}
