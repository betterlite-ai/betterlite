#![cfg(test)]

use betterlite_auth::identity::ExecutionMode;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentConfig, PatchAgentRequest};

use super::identity_request_from_config;
use super::identity_request_from_patch;
use crate::agent_endpoints::identity_admin::validate::IdentityField;

const IDENTITY: &str = r#"{"provider":"microsoft_entra","tenant_id":"00000000-0000-0000-0000-000000000001","client_id":"00000000-0000-0000-0000-000000000002"}"#;

fn config(fields: &str) -> AgentConfig {
    serde_json::from_str(fields).unwrap()
}

fn patch(fields: &str) -> PatchAgentRequest {
    serde_json::from_str(fields).unwrap()
}

fn value_of(identity: &IdentityField) -> AgentJson {
    match identity {
        IdentityField::Value(value) => value.clone(),
        IdentityField::Absent => panic!("the identity is absent"),
        IdentityField::Null => panic!("the identity is null"),
    }
}

#[test]
fn the_config_identity_keeps_absent_null_and_value_apart() {
    let absent = identity_request_from_config(&config(r#"{"agent_name":"writer"}"#)).unwrap();
    assert!(matches!(absent.identity, IdentityField::Absent));
    let null = identity_request_from_config(&config(r#"{"agent_name":"writer","identity":null}"#))
        .unwrap();
    assert!(matches!(null.identity, IdentityField::Null));
    let set = identity_request_from_config(&config(&format!(
        r#"{{"agent_name":"writer","identity":{IDENTITY}}}"#
    )))
    .unwrap();
    let value = value_of(&set.identity);
    assert_eq!(
        value
            .pointer("/provider")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "microsoft_entra"
    );
    assert_eq!(
        value
            .pointer("/tenant_id")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "00000000-0000-0000-0000-000000000001"
    );
}

#[test]
fn the_patch_identity_keeps_absent_null_and_value_apart() {
    let absent = identity_request_from_patch(&patch("{}")).unwrap();
    assert!(matches!(absent.identity, IdentityField::Absent));
    let null = identity_request_from_patch(&patch(r#"{"identity":null}"#)).unwrap();
    assert!(matches!(null.identity, IdentityField::Null));
    let set =
        identity_request_from_patch(&patch(&format!(r#"{{"identity":{IDENTITY}}}"#))).unwrap();
    let value = value_of(&set.identity);
    assert_eq!(
        value
            .pointer("/client_id")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "00000000-0000-0000-0000-000000000002"
    );
}

#[test]
fn the_execution_mode_is_copied_for_config_and_patch() {
    let configured = identity_request_from_config(&config(
        r#"{"agent_name":"writer","execution_mode":"both"}"#,
    ))
    .unwrap();
    assert_eq!(configured.execution_mode, Some(ExecutionMode::Both));
    let patched = identity_request_from_patch(&patch(r#"{"execution_mode":"delegated"}"#)).unwrap();
    assert_eq!(patched.execution_mode, Some(ExecutionMode::Delegated));
    let plain = identity_request_from_patch(&patch("{}")).unwrap();
    assert_eq!(plain.execution_mode, None);
}
