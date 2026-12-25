#![cfg(test)]

#[path = "seed/mod.rs"]
mod seed;
#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeMap;

use betterlite_postgres_fixture::finops::FinOpsSeed;
use betterlite_postgres_fixture::finops::model::KeyMetadataRow;
use betterlite_postgres_fixture::seed::{FixtureSeed, KeyRow};
use secrecy::SecretString;
use seed::admin_seed;
use support::{Dashboard, ProxySpec};

// Two local content-filter guardrails and a config parent policy for the policy forms; no external call.
const CONFIG: &str = "model_list:\n  - model_name: browser-model\n    litellm_params:\n      model: openai/browser-model\n      api_key: sk-browser-model-unused\nguardrails:\n  - guardrail_name: blocked-words\n    litellm_params:\n      guardrail: litellm_content_filter\n      mode: pre_call\n      blocked_words:\n        - {keyword: forbidden, action: BLOCK}\n  - guardrail_name: secret-words\n    litellm_params:\n      guardrail: litellm_content_filter\n      mode: pre_call\n      blocked_words:\n        - {keyword: classified, action: MASK}\npolicies:\n  baseline:\n    description: Parent policy for every care route\n    guardrails: {add: [blocked-words]}\n";
const PREFIXED_CONFIG: &str = "model_list:\n  - model_name: browser-model\n    litellm_params:\n      model: openai/browser-model\n      api_key: sk-browser-model-unused\nguardrails:\n  - guardrail_name: blocked-words\n    litellm_params:\n      guardrail: litellm_content_filter\n      mode: pre_call\n      blocked_words:\n        - {keyword: forbidden, action: BLOCK}\n  - guardrail_name: secret-words\n    litellm_params:\n      guardrail: litellm_content_filter\n      mode: pre_call\n      blocked_words:\n        - {keyword: classified, action: MASK}\npolicies:\n  baseline:\n    description: Parent policy for every care route\n    guardrails: {add: [blocked-words]}\ngeneral_settings:\n  litellm_key_header_name: X-Betterlite-Key\n";
// the template catalog would otherwise fetch LiteLLM's GitHub copy on every policies page load
const LOCAL_TEMPLATES: [(&str, &str); 1] = [("LITELLM_LOCAL_POLICY_TEMPLATES", "True")];
const CARE_KEY: &str = "sk-dashboard-browser-care-agent";

// The admin plus one aliased key, which the attachment form and the policy simulator offer by alias.
fn governance_seed() -> FixtureSeed {
    FixtureSeed {
        keys: vec![KeyRow {
            token: SecretString::from(CARE_KEY),
            user_id: "default_user_id".to_owned(),
            team_id: None,
            role: None,
            blocked: None,
            expires: None,
            models: Vec::new(),
            allowed_routes: Vec::new(),
            access_group_ids: Vec::new(),
            project_id: None,
            metadata: BTreeMap::new(),
        }],
        finops: Some(FinOpsSeed {
            organizations: Vec::new(),
            key_metadata: vec![KeyMetadataRow {
                token: SecretString::from(CARE_KEY),
                key_alias: Some("care-agent".to_owned()),
                organization_id: None,
                team_organization_id: None,
            }],
            daily_usage: Vec::new(),
            config_rows: Vec::new(),
        }),
        ..admin_seed()
    }
}

// Both passes run every spec under tools/dashboard/browser/governance on one database, so each spec names its rows by pass.
#[test]
fn dashboard_governance_pages() {
    let mut dashboard = Dashboard::provision(governance_seed());
    let root = dashboard.start(&ProxySpec {
        config: CONFIG,
        root_path: "",
        env: &LOCAL_TEMPLATES,
    });
    dashboard.browse(&root, &["governance/"], &[]);

    let prefixed = dashboard.start(&ProxySpec {
        config: PREFIXED_CONFIG,
        root_path: "/gateway",
        env: &LOCAL_TEMPLATES,
    });
    let expected = [
        ("DASHBOARD_ROOT_PATH", "/gateway"),
        ("DASHBOARD_AUTH_HEADER", "X-Betterlite-Key"),
    ];
    dashboard.browse(&prefixed, &["governance/"], &expected);
}
