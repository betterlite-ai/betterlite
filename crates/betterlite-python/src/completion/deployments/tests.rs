#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use secrecy::ExposeSecret as _;

use super::{all, fallback_arguments, prepare_fallbacks};
use crate::completion::convert::CallWire;
use crate::completion::session::SessionCore;
use crate::completion::setup::global_credentials;

#[test]
fn fallback_keeps_model_metadata_without_the_primary_id() {
    let mut wire: CallWire = serde_json::from_str(
        r#"{"arguments":{
            "model":"openai/gpt-4o","model_info":{"id":"east","base_model":"gpt-4o"},
            "fallbacks":["openai/gpt-4o-mini",{"api_base":"https://west.test/v1"},
                         {"model":"openai/gpt-4o","model_info":{"id":"pinned"}},false]
        }}"#,
    )
    .unwrap();
    prepare_fallbacks(&mut wire);
    let expected_request: RequestMap = serde_json::from_str(
        r#"{
            "model":"openai/gpt-4o","model_info":{"id":"east","base_model":"gpt-4o"},
            "fallbacks":[
                {"model":"openai/gpt-4o-mini","model_info":{"base_model":"gpt-4o"}},
                {"api_base":"https://west.test/v1","model_info":{"base_model":"gpt-4o"}},
                {"model":"openai/gpt-4o","model_info":{"id":"pinned"}},false
            ]
        }"#,
    )
    .unwrap();
    assert_eq!(wire.arguments, expected_request);
    let Some(Json::List(entries)) = wire.arguments.get("fallbacks") else {
        panic!("the prepared request must carry the fallback list");
    };
    let attempt = fallback_arguments(&wire.arguments, &entries[0]);
    let expected: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-4o-mini","model_info":{"base_model":"gpt-4o"}}"#,
    )
    .unwrap();
    assert_eq!(attempt, expected);
    let same_model = fallback_arguments(&wire.arguments, &entries[1]);
    assert_eq!(same_model.get("model"), wire.arguments.get("model"));
    assert_eq!(same_model.get("model_info"), expected.get("model_info"));
    assert!(!fallback_arguments(&wire.arguments, &entries[3]).contains_key("model"));
}

#[test]
fn session_fallbacks_are_applied_once_unless_overridden() {
    let mut wire: CallWire = serde_json::from_str(
        r#"{"arguments":{"model_info":{"id":"east"},"fallbacks":null},
            "settings":{"model_fallbacks":["openai/gpt-4o"]}}"#,
    )
    .unwrap();
    prepare_fallbacks(&mut wire);
    let expected: RequestMap = serde_json::from_str(
        r#"{"model_info":{"id":"east"},"fallbacks":[{"model":"openai/gpt-4o","model_info":{}}]}"#,
    )
    .unwrap();
    assert_eq!(wire.arguments, expected);
    assert!(wire.settings.model_fallbacks.is_none());
    let mut explicit: CallWire = serde_json::from_str(
        r#"{"arguments":{"fallbacks":[]},"settings":{"model_fallbacks":["unused"]}}"#,
    )
    .unwrap();
    prepare_fallbacks(&mut explicit);
    assert_eq!(
        explicit.arguments.get("fallbacks"),
        Some(&Json::List(Vec::new()))
    );
    assert!(explicit.settings.model_fallbacks.is_none());
}

#[test]
fn unpinned_models_keep_string_fallbacks() {
    let mut wire: CallWire = serde_json::from_str(
        r#"{"arguments":{"model_info":{"base_model":"gpt-4o"}},
            "settings":{"model_fallbacks":["openai/gpt-4o-mini"]}}"#,
    )
    .unwrap();
    prepare_fallbacks(&mut wire);
    let fallback = Json::Text(String::from("openai/gpt-4o-mini"));
    assert_eq!(
        wire.arguments.get("fallbacks"),
        Some(&Json::List(vec![fallback.clone()]))
    );
    let attempt = fallback_arguments(&wire.arguments, &fallback);
    assert_eq!(attempt.get("model"), Some(&fallback));
    assert_eq!(attempt.get("model_info"), wire.arguments.get("model_info"));
    assert!(!attempt.contains_key("fallbacks"));
}

#[tokio::test]
async fn fallbacks_without_ids_use_their_own_models_and_credentials() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    let mut wire: CallWire = serde_json::from_str(
        r#"{"arguments":{
            "model":"openai/gpt-4o","model_info":{"id":"east"},
            "api_base":"https://east.test/v1","api_key":"sk-east",
            "fallbacks":[
                "anthropic/claude-3-5-sonnet-20240620",
                {"model":"openai/gpt-4o-mini","api_base":"https://west.test/v1","api_key":"sk-west"}
            ]
        }}"#,
    )
    .unwrap();
    prepare_fallbacks(&mut wire);
    let settings = wire.settings.into_settings(0);
    let globals = global_credentials(&settings);
    let found = all(&core, &wire.arguments, &settings, &globals);
    assert_eq!(found.len(), 3);
    assert_eq!(found[0].model_id, "east");
    assert_eq!(found[1].model_id, "claude-3-5-sonnet-20240620");
    assert_eq!(
        found[1].litellm_model,
        "anthropic/claude-3-5-sonnet-20240620"
    );
    assert_eq!(found[2].model_id, "gpt-4o-mini");
    assert_eq!(found[2].litellm_model, "openai/gpt-4o-mini");
    assert_eq!(found[2].api_base, "https://west.test/v1");
    assert_eq!(
        found[2].api_key.as_ref().unwrap().expose_secret(),
        "sk-west"
    );
}

#[tokio::test]
async fn completion_keeps_distinct_router_ids_for_the_same_provider_model() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    let mut wire: CallWire = serde_json::from_str(
        r#"{"arguments":{
            "model":"openai/gpt-4o","model_info":{"id":"east"},
            "api_base":"https://east.test/v1","api_key":"sk-deployment",
            "fallbacks":[{
                "model":"openai/gpt-4o","model_info":{"id":"west"},
                "api_base":"https://west.test/v1"
            }]
        }}"#,
    )
    .unwrap();
    prepare_fallbacks(&mut wire);
    let settings = wire.settings.into_settings(0);
    let globals = global_credentials(&settings);
    let found = all(&core, &wire.arguments, &settings, &globals);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].model_id, "east");
    assert_eq!(found[0].api_base, "https://east.test/v1");
    assert_eq!(found[1].model_id, "west");
    assert_eq!(found[1].api_base, "https://west.test/v1");
}

#[tokio::test]
async fn completion_keeps_the_resolved_deployment_identity_and_credentials() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    let wire: CallWire = serde_json::from_str(
        r#"{"arguments":{"model":"openai/gpt-4o","api_base":"https://provider.test/v1","api_key":"sk-deployment"}}"#,
    )
    .unwrap();
    let settings = wire.settings.into_settings(0);
    let globals = global_credentials(&settings);
    let found = all(&core, &wire.arguments, &settings, &globals);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].model_id, "gpt-4o");
    assert_eq!(found[0].api_base, "https://provider.test/v1");
    assert_eq!(
        found[0].api_key.as_ref().unwrap().expose_secret(),
        "sk-deployment"
    );
}
