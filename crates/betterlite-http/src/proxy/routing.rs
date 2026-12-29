use std::sync::Arc;

use betterlite_config::proxy::bypass::Mount;
use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_config::sections::provider_url_destination::pattern::Scheme;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use reqwest::{ClientBuilder, Proxy};
use secrecy::ExposeSecret as _;

#[derive(Clone, Copy)]
pub(super) enum Follow {
    Redirects,
    Never,
}

fn forward_proxy(policy: &Arc<ProxyPolicy>, server: &Arc<ProxyServer>, mount: &Mount) -> Proxy {
    let protocol = match mount.scheme {
        Scheme::Http => "http",
        Scheme::Https => "https",
    };
    let target = format!("{protocol}://{}:{}", server.host, server.port);
    let routing = Arc::clone(policy);
    let chosen = Arc::clone(server);
    let mut proxy = Proxy::custom(move |url| match routing.route(url) {
        Some(ProxyRoute::Forward(found)) if Arc::ptr_eq(found, &chosen) => Some(target.clone()),
        Some(
            ProxyRoute::Forward(_) | ProxyRoute::Unsupported { .. } | ProxyRoute::Invalid { .. },
        )
        | None => None,
    });
    if mount.httpx {
        proxy = proxy.headers(HeaderMap::from_iter([(
            ACCEPT,
            HeaderValue::from_static("*/*"),
        )]));
    }
    match &server.credentials {
        Some(credentials) => {
            proxy.basic_auth(&credentials.username, credentials.password.expose_secret())
        }
        None => proxy,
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
            configured = configured.proxy(forward_proxy(policy, server, mount));
        }
    }
    configured
}
