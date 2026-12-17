#![cfg(test)]

use super::support::guard;
use crate::guardrail_base::contract::GuardrailContract as _;

#[test]
fn identifies_prompt_security() {
    let expected = serde_json::from_str(
        r#"{"model":"PromptSecurityGuardrailConfigModel","ui_friendly_name":"Prompt Security"}"#,
    )
    .unwrap();
    assert_eq!(guard().get_config_model(), Some(expected));
}
