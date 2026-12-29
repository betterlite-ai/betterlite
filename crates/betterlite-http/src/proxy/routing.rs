use std::sync::Arc;

use betterlite_config::proxy::bypass::exchange_exclusions;
use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_config::sections::provider_url_destination::pattern::Scheme;
use reqwest::{ClientBuilder, NoProxy, Proxy, Url};
use secrecy::ExposeSecret as _;

use super::transport_error::TransportError;
use super::{ProxiedClient, policy_builder};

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
    authenticated(proxy, server)
}

fn authenticated(proxy: Proxy, server: &ProxyServer) -> Proxy {
    match &server.credentials {
        Some(credentials) => {
            proxy.basic_auth(&credentials.username, credentials.password.expose_secret())
        }
        None => proxy,
    }
}

impl ProxiedClient {
    pub fn exchange_client(
        &self,
        builder: ClientBuilder,
        url: &Url,
    ) -> Result<Self, TransportError> {
        if let Some(error) = self.rejected(url) {
            return Err(TransportError::Rejected(error));
        }
        let routes = &self.policy.primary;
        let route = routes
            .get_key_value(url.scheme())
            .or_else(|| routes.get_key_value("all"))
            .or_else(|| self.policy.fallback.get_key_value(url.scheme()));
        // Clear the shared custom matchers so reqwest applies NoProxy to the exchange URL.
        let mut configured = policy_builder(builder, &self.policy, self.limits)
            .no_proxy()
            .http1_only()
            .pool_max_idle_per_host(0)
            .gzip(true)
            .deflate(true);
        if let Some((mount, ProxyRoute::Forward(server))) = route {
            let proxy =
                Proxy::all(proxy_url(server, mount.scheme)).map_err(TransportError::Build)?;
            let exclusions = NoProxy::from_string(&exchange_exclusions(&self.policy, url));
            configured = configured.proxy(authenticated(proxy, server).no_proxy(exclusions));
        }
        let mut exchange = self.clone();
        exchange.client = configured.build().map_err(TransportError::Build)?;
        Ok(exchange)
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
