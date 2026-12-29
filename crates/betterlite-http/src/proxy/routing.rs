use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
use std::sync::Arc;

use betterlite_config::proxy::bypass::endpoint::httpx_mount;
use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_config::sections::provider_url_destination::pattern::Scheme;
use http::Uri;
use reqwest::dns::{self, Addrs, Name, Resolving};
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use reqwest::{ClientBuilder, Proxy, Url};
use secrecy::ExposeSecret as _;
use url::Host;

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

type Alias = Option<Arc<(String, u16)>>;

struct ExchangeDns(Arc<(String, u16)>, Arc<dyn Resolve>);

impl dns::Resolve for ExchangeDns {
    fn resolve(&self, _: Name) -> Resolving {
        let proxy = Arc::clone(&self.0);
        let resolver = Arc::clone(&self.1);
        Box::pin(async move {
            let addresses = resolver.resolve(&proxy.0, proxy.1).await?;
            let result: Addrs = Box::new(addresses.into_iter());
            Ok(result)
        })
    }
}

fn proxy_url(server: &ProxyServer, scheme: Scheme, exchange: Option<&mut Alias>) -> Option<String> {
    let protocol = match scheme {
        Scheme::Http => "http",
        Scheme::Https => "https",
    };
    let host = server.host.as_str();
    let target = format!("{protocol}://{host}:{}/", server.port);
    target.parse::<Uri>().ok()?;
    if let Ok(parsed) = Url::parse(&target) {
        if parsed.host_str() == Some(host) || matches!(parsed.host(), Some(Host::Ipv6(_))) {
            return Some(target);
        }
        // Only plain decimal components have the same legacy IPv4 meaning in getaddrinfo and URL parsing.
        let decimal = host.split('.').all(|part| {
            part == "0" || !part.starts_with(['0', '+']) && part.parse::<u32>().is_ok()
        });
        if exchange.is_none() && scheme == Scheme::Http && decimal {
            return Some(target);
        }
    }
    let alias = exchange.filter(|_| scheme == Scheme::Http)?;
    let address = Arc::new((host.trim_matches(['[', ']']).to_owned(), server.port));
    let key = BuildHasherDefault::<DefaultHasher>::default().hash_one(Arc::as_ptr(&address));
    *alias = Some(address);
    Some(format!("http://exchange-{key:x}.invalid:{}", server.port))
}

fn forward_proxy(
    policy: &Arc<ProxyPolicy>,
    server: &Arc<ProxyServer>,
    target: String,
    tunnel: bool,
) -> Proxy {
    let routing = Arc::clone(policy);
    let chosen = Arc::clone(server);
    let proxy = Proxy::custom(move |url| match routing.route(url) {
        Some(ProxyRoute::Forward(found)) if Arc::ptr_eq(found, &chosen) => {
            (tunnel == (url.scheme() == "https")).then(|| target.clone())
        }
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

pub(super) fn check_send(client: &ProxiedClient, url: &Url) -> Result<(), TransportError> {
    if httpx_mount(&client.policy, url.scheme()).is_some()
        && let Some(error) = client.rejected(url)
    {
        return Err(TransportError::Rejected(error));
    }
    Ok(())
}

pub(super) fn host_error(policy: &ProxyPolicy, url: &Url, host: &ProxyServer) -> Option<HttpError> {
    let mount = httpx_mount(policy, url.scheme())?;
    let name = &mount.target;
    proxy_url(host, mount.scheme, None)
        .is_none()
        .then(|| HttpError::InvalidProxyUrl { name: name.clone() })
}

fn exchange_proxy(
    client: &ProxiedClient,
    url: &Url,
    alias: &mut Alias,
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
    let target = proxy_url(server, mount.scheme, Some(alias)).ok_or_else(|| {
        TransportError::Rejected(HttpError::InvalidProxyUrl {
            name: mount.target.clone(),
        })
    })?;
    let mut proxy = forward_proxy(&client.policy, server, target, url.scheme() == "https");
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
        Self::exchange_with_dns(client, configured, request, Arc::new(SystemResolver)).await
    }

    pub(super) async fn exchange_with_dns(
        client: &ProxiedClient,
        mut configured: ClientBuilder,
        request: OutboundRequest,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Self, TransportError> {
        let mut alias = None;
        let proxy = exchange_proxy(client, &request.url, &mut alias)?;
        if let Some(selected) = proxy {
            configured = configured.proxy(selected);
        }
        if let Some(server) = alias {
            configured = configured.dns_resolver(ExchangeDns(server, resolver));
        }
        let mut scoped = client.clone();
        scoped.client = configured.build().map_err(TransportError::Build)?;
        let (built, lease) = scoped.lease(request)?;
        let response = scoped.exchange(built, lease, Follow::Never, None).await?;
        response.buffered(client.limits.body_bytes).await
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
    let mut invalid = false;
    for (mount, route) in policy.primary.iter().chain(&policy.fallback) {
        if let ProxyRoute::Forward(server) = route
            && let Some(target) = proxy_url(server, mount.scheme, None)
        {
            let mut tunnel = forward_proxy(policy, server, target.clone(), true);
            if httpx_mount(policy, "https").is_some() {
                let accept = HeaderValue::from_static("*/*");
                tunnel = tunnel.headers(HeaderMap::from_iter([(ACCEPT, accept)]));
            }
            configured = configured
                .proxy(tunnel)
                .proxy(forward_proxy(policy, server, target, false));
        } else if httpx_mount(policy, &mount.target).is_some() {
            invalid = true;
        }
    }
    if invalid {
        let routing = Arc::new(policy.as_ref().clone());
        let key = BuildHasherDefault::<DefaultHasher>::default().hash_one(Arc::as_ptr(&routing));
        let name = format!("rejected-{key:x}.invalid");
        let target = format!("http://{name}");
        let reject = Proxy::custom(move |url| routing.route(url).map(|_| target.clone()));
        configured = configured.resolve_to_addrs(&name, &[]).proxy(reject);
    }
    configured
}
