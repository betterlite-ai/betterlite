#![cfg(test)]

#[path = "dashboard_analytics_pages/daily.rs"]
mod daily;
#[path = "dashboard_analytics_pages/fixture.rs"]
mod fixture;
#[path = "seed/mod.rs"]
mod seed;
#[path = "support/mod.rs"]
mod support;

use std::net::TcpListener;

use fixture::{CONFIG, analytics_seed};
use support::{Dashboard, ProxySpec};

// analytics-pages/provider.ts listens here while the usage chat runs; the gateway reaches no real provider.
fn provider_port() -> String {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port for the provider mock")
        .port()
        .to_string()
}

// Logs, usage, old usage, the usage chat, cost tracking, CloudZero and cost optimization at the root as the admin.
#[test]
fn analytics_pages_round_trip() {
    let port = provider_port();
    let base = format!("http://127.0.0.1:{port}/v1");
    let mut dashboard = Dashboard::provision(analytics_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[
            ("OPENAI_API_BASE", base.as_str()),
            ("OPENAI_API_KEY", "sk-provider-mock-unused"),
            ("TZ", "UTC"),
        ],
    });
    let pages = [
        "analytics-pages/logs.spec.ts",
        "analytics-pages/usage.spec.ts",
        "analytics-pages/cost.spec.ts",
    ];
    dashboard.browse(&root, &pages, &[("DASHBOARD_PROVIDER_PORT", port.as_str())]);
}

// The same pages under /gateway with a custom key header: the admin, an invited viewer and u-two signed in again.
#[test]
fn analytics_pages_prefixed_viewer() {
    let config = format!("{CONFIG}  litellm_key_header_name: X-Betterlite-Key\n");
    let mut dashboard = Dashboard::provision(analytics_seed());
    let prefixed = dashboard.start(&ProxySpec {
        config: &config,
        root_path: "/gateway",
        env: &[],
    });
    let expected = [
        ("DASHBOARD_ROOT_PATH", "/gateway"),
        ("DASHBOARD_AUTH_HEADER", "X-Betterlite-Key"),
    ];
    dashboard.browse(&prefixed, &["analytics-pages/prefixed.spec.ts"], &expected);
}
