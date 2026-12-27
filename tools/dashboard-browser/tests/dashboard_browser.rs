#![cfg(test)]

#[path = "seed/mod.rs"]
mod seed;
#[path = "support/mod.rs"]
mod support;

use seed::admin_seed;
use support::{Dashboard, ProxySpec};

// the breach check calls a public API, which the CI runner must not depend on
const CONFIG: &str =
    "model_list: []\ngeneral_settings:\n  password_policy_check_breached_passwords: false\n";
const HEADER_CONFIG: &str = "model_list: []\ngeneral_settings:\n  password_policy_check_breached_passwords: false\n  litellm_key_header_name: X-Betterlite-Key\n";
const LOGO: &str = "https://brand.invalid/logo.png";
const FAVICON: &str = "https://brand.invalid/favicon.ico";

#[test]
fn dashboard_browser_boots() {
    let mut dashboard = Dashboard::provision(admin_seed());

    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[],
    });
    dashboard.browse(&root, &["bootstrap/boot.spec.ts"], &[]);

    let theme = [("UI_LOGO_PATH", LOGO), ("LITELLM_FAVICON_URL", FAVICON)];
    let prefixed = dashboard.start(&ProxySpec {
        config: HEADER_CONFIG,
        root_path: "/gateway",
        env: &theme,
    });
    let expected = [
        ("DASHBOARD_ROOT_PATH", "/gateway"),
        ("DASHBOARD_AUTH_HEADER", "X-Betterlite-Key"),
        ("DASHBOARD_LOGO_URL", LOGO),
        ("DASHBOARD_FAVICON_URL", FAVICON),
    ];
    dashboard.browse(&prefixed, &["bootstrap/boot.spec.ts"], &expected);

    let disabled = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[("DISABLE_ADMIN_UI", "true")],
    });
    dashboard.browse(&disabled, &["bootstrap/disabled.spec.ts"], &[]);
}
