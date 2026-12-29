use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
use std::sync::Arc;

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

struct ExchangeDns(Arc<ProxyServer>, Arc<dyn Resolve>);

impl dns::Resolve for ExchangeDns {
    fn resolve(&self, _: Name) -> Resolving {
        let proxy = Arc::clone(&self.0);
        let resolver = Arc::clone(&self.1);
        Box::pin(async move {
            let host = proxy.host.trim_matches(['[', ']']);
            let addresses = resolver.resolve(host, proxy.port).await?;
            let result: Addrs = Box::new(addresses.into_iter());
            Ok(result)
        })
    }
}

fn proxy_url(
    server: &Arc<ProxyServer>,
    scheme: Scheme,
    exchange: Option<&mut Option<Arc<ProxyServer>>>,
) -> Option<String> {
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
        let numeric = matches!(parsed.host(), Some(Host::Ipv4(_)));
        if exchange.is_none() && scheme == Scheme::Http && numeric {
            return Some(target);
        }
    }
    let alias = exchange.filter(|_| scheme == Scheme::Http)?;
    *alias = Some(Arc::clone(server));
    Some(format!("http://exchange.invalid:{}", server.port))
}

fn forward_proxy(
    policy: &Arc<ProxyPolicy>,
    server: &Arc<ProxyServer>,
    target: String,
    tunnel: bool,
) -> Proxy {
    let routing = Arc::clone(policy);
    let chosen = Arc::clone(server);
    let mut proxy = Proxy::custom(move |url| match routing.route(url) {
        Some(ProxyRoute::Forward(found)) if Arc::ptr_eq(found, &chosen) => {
            (tunnel == (url.scheme() == "https")).then(|| target.clone())
        }
        Some(
            ProxyRoute::Forward(_) | ProxyRoute::Unsupported { .. } | ProxyRoute::Invalid { .. },
        )
        | None => None,
    });
    if tunnel && policy.httpx_mount("https").is_some() {
        let accept = HeaderValue::from_static("*/*");
        proxy = proxy.headers(HeaderMap::from_iter([(ACCEPT, accept)]));
    }
    // Only custom proxies let basic_auth encode the decoded credentials without a URL round trip.
    match &server.credentials {
        Some(credentials) => {
            proxy.basic_auth(&credentials.username, credentials.password.expose_secret())
        }
        None => proxy,
    }
}

impl ProxiedClient {
    pub(crate) fn rejected(&self, url: &Url) -> Option<HttpError> {
        match self.policy.route(url)? {
            ProxyRoute::Unsupported { scheme } => Some(HttpError::UnsupportedProxyScheme {
                scheme: scheme.clone(),
            }),
            ProxyRoute::Invalid { name } => Some(HttpError::InvalidProxyUrl { name: name.clone() }),
            ProxyRoute::Forward(server) => {
                let mount = self.policy.httpx_mount(url.scheme())?;
                proxy_url(server, mount.scheme, None).is_none().then(|| {
                    HttpError::InvalidProxyUrl {
                        name: mount.target.clone(),
                    }
                })
            }
        }
    }
}

fn exchange_proxy(
    client: &ProxiedClient,
    url: &Url,
    alias: &mut Option<Arc<ProxyServer>>,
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
    let tunnel = url.scheme() == "https";
    Ok(Some(forward_proxy(&client.policy, server, target, tunnel)))
}

impl UpstreamResponse {
    pub async fn from_exchange(
        client: &ProxiedClient,
        builder: ClientBuilder,
        request: OutboundRequest,
    ) -> Result<Self, TransportError> {
        // Replace the provider's custom matchers and pool for each token grant.
        let http = policy_builder(builder, &client.policy, client.limits)
            .no_proxy()
            .http1_only()
            .http1_max_headers(EXCHANGE_HEADER_COUNT)
            .gzip(true)
            .deflate(true);
        Self::exchange_with_dns(client, http, request, Arc::new(SystemResolver)).await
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
        scoped
            .exchange(built, lease, Follow::Never, None)
            .await?
            .buffered(client.limits.body_bytes)
            .await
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
            configured = configured
                .proxy(forward_proxy(policy, server, target.clone(), true))
                .proxy(forward_proxy(policy, server, target, false));
        } else if policy.httpx_mount(&mount.target).is_some() {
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
