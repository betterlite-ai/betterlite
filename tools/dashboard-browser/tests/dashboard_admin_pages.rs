#![cfg(test)]

#[path = "seed/mod.rs"]
mod seed;
#[path = "support/mod.rs"]
mod support;

use seed::admin_seed;
use support::{Dashboard, ProxySpec};

// one fixed local model for the key, team and organization pickers; the breach check would call a public API
const CONFIG: &str = "model_list:\n  - model_name: browser-model\n    litellm_params:\n      model: openai/browser-model\n      api_key: sk-browser-model-unused\ngeneral_settings:\n  password_policy_check_breached_passwords: false\n";
const PREFIXED_CONFIG: &str = "model_list:\n  - model_name: browser-model\n    litellm_params:\n      model: openai/browser-model\n      api_key: sk-browser-model-unused\ngeneral_settings:\n  password_policy_check_breached_passwords: false\n  litellm_key_header_name: X-Betterlite-Key\n";

#[test]
fn management_pages_round_trip() {
    let mut dashboard = Dashboard::provision(admin_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[],
    });
    dashboard.browse(&root, &["admin-pages/round-trip.spec.ts"], &[]);
}

#[test]
fn management_pages_scoped_roles() {
    let mut dashboard = Dashboard::provision(admin_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[],
    });
    dashboard.browse(&root, &["admin-pages/scoped-roles.spec.ts"], &[]);

    let prefixed = dashboard.start(&ProxySpec {
        config: PREFIXED_CONFIG,
        root_path: "/gateway",
        env: &[],
    });
    let expected = [
        ("DASHBOARD_ROOT_PATH", "/gateway"),
        ("DASHBOARD_AUTH_HEADER", "X-Betterlite-Key"),
    ];
    dashboard.browse(&prefixed, &["admin-pages/prefixed.spec.ts"], &expected);
}
