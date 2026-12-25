#![cfg(test)]

use super::messages::filter_roles;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use serde_json::from_str;

#[test]
fn keeps_fields_when_renaming() {
    let messages: Vec<GuardrailValue> = from_str(r#"[{"role":"tool","tool_call_id":"ID","content":"result"},{"role":"system"},{"role":"function"},{"role":"user"},{"role":"assistant"},{"role":"developer"}]"#).unwrap();
    let protected: Vec<GuardrailValue> =
        from_str(r#"[{"role":"system"},{"role":"user"},{"role":"assistant"}]"#).unwrap();
    let transformed: Vec<GuardrailValue> = from_str(r#"[{"role":"other","tool_call_id":"ID","content":"result"},{"role":"system"},{"role":"other"},{"role":"user"},{"role":"assistant"},{"role":"other"}]"#).unwrap();
    assert_eq!(filter_roles(messages.clone(), false), protected);
    assert_eq!(filter_roles(messages, true), transformed);
}
