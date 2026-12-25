#![cfg(test)]

#[path = "dashboard_analytics_pages/daily.rs"]
mod daily;
#[path = "dashboard_analytics_pages/fixture.rs"]
mod fixture;
#[path = "seed/mod.rs"]
mod seed;
#[path = "support/mod.rs"]
mod support;

use fixture::{CONFIG, analytics_seed};
use support::{Dashboard, ProxySpec};

// Logs, usage, old usage, the usage chat, cost tracking, CloudZero and cost optimization at the root as the admin.
#[test]
fn analytics_pages_round_trip() {
    let mut dashboard = Dashboard::provision(analytics_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[("TZ", "UTC")],
    });
    let pages = [
        "analytics-pages/logs.spec.ts",
        "analytics-pages/usage.spec.ts",
        "analytics-pages/cost.spec.ts",
    ];
    dashboard.browse(&root, &pages, &[]);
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
