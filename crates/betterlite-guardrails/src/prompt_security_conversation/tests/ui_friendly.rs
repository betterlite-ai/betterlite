#![cfg(test)]

use super::PromptSecurityConfigModel;
use betterlite_config::sections::guardrail_identity::config_models::GuardrailConfigModelIdentity as _;

#[test]
fn prompt_security_label() {
    assert_eq!(
        PromptSecurityConfigModel::ui_friendly_name(),
        "Prompt Security"
    );
}
