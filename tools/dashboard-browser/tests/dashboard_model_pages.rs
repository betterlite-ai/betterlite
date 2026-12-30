#![cfg(test)]

#[path = "seed/mod.rs"]
mod seed;
#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeMap;

use betterlite_postgres_fixture::seed::{FixtureSeed, TeamRow};
use seed::admin_seed;
use support::{Dashboard, ProxySpec};

// Two chat models the provider mock answers and a blocking content filter for the compliance test; the forms store deployments, and the breach check would call a public API.
const CONFIG: &str = "model_list:\n  - model_name: browser-model\n    litellm_params:\n      model: openai/browser-model\n    model_info:\n      mode: chat\n  - model_name: browser-compare\n    litellm_params:\n      model: openai/browser-compare\n    model_info:\n      mode: chat\nguardrails:\n  - guardrail_name: blocked-words\n    litellm_params:\n      guardrail: litellm_content_filter\n      mode: pre_call\n      blocked_words:\n        - {keyword: forbidden, action: BLOCK}\ngeneral_settings:\n  store_model_in_db: true\n  password_policy_check_breached_passwords: false\n";

// The admin login row and the team the Team-BYOK form picks; every model, credential and setting comes from the forms.
fn model_seed() -> FixtureSeed {
    FixtureSeed {
        teams: vec![TeamRow {
            team_id: "research".to_owned(),
            team_alias: Some("Research".to_owned()),
            models: Vec::new(),
            access_group_ids: Vec::new(),
            metadata: BTreeMap::new(),
        }],
        ..admin_seed()
    }
}

#[test]
fn model_pages_round_trip() {
    let mut dashboard = Dashboard::provision(model_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[],
    });
    // each spec is its own Playwright run, in walk order, so a later page reads what an earlier one saved
    dashboard.browse(&root, &["model-pages/models.spec.ts"], &[]);
    dashboard.browse(&root, &["model-pages/routing.spec.ts"], &[]);
    dashboard.browse(&root, &["model-pages/hub.spec.ts"], &[]);
    dashboard.browse(&root, &["model-pages/playground.spec.ts"], &[]);

    // the playground SDK base follows the discovered proxy base, so this pass catches a route missing under the prefix
    let prefixed = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "/gateway",
        env: &[],
    });
    dashboard.browse(
        &prefixed,
        &["model-pages/prefixed.spec.ts"],
        &[("DASHBOARD_ROOT_PATH", "/gateway")],
    );
}

#[test]
fn model_pages_member_scope() {
    let mut dashboard = Dashboard::provision(model_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &[],
    });
    dashboard.browse(&root, &["model-pages/member.spec.ts"], &[]);
}
