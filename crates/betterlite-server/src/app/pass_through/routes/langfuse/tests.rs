#![cfg(test)]

mod adapters;
mod url_guard_config;

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_http::user_url::validate::Resolve;

use super::adapters::UrlGuardAdapter;

const PUBLIC_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
const PRIVATE_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));

// every host resolves to the one address a test names, so no test reaches DNS
struct FixedResolver {
    address: IpAddr,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Resolve for FixedResolver {
    async fn resolve(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![SocketAddr::new(self.address, port)])
    }
}

fn loaded(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn guard(
    yaml: &str,
    verification: &Verification,
    address: IpAddr,
) -> UrlGuardAdapter<FixedResolver> {
    let resolver = FixedResolver {
        address,
        calls: Arc::default(),
    };
    UrlGuardAdapter::from_config(&loaded(yaml), verification, resolver)
}
