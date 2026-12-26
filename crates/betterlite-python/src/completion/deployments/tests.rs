#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use secrecy::ExposeSecret as _;

use super::{all, fallback_arguments};
use crate::completion::convert::CallWire;
use crate::completion::session::SessionCore;
use crate::completion::setup::global_credentials;

#[test]
fn fallback_keeps_model_metadata_without_the_primary_id() {
    let arguments: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-4o","model_info":{"id":"east","base_model":"gpt-4o"}}"#,
    )
    .unwrap();
    let entry = Json::Text(String::from("openai/gpt-4o-mini"));
    let attempt = fallback_arguments(&arguments, &entry);
    let expected: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-4o-mini","model_info":{"base_model":"gpt-4o"}}"#,
    )
    .unwrap();
    assert_eq!(attempt, expected);
    let overrides = serde_json::from_str(r#"{"api_base":"https://west.test/v1"}"#).unwrap();
    let same_model = fallback_arguments(&arguments, &overrides);
    assert_eq!(same_model.get("model"), arguments.get("model"));
    assert_eq!(same_model.get("model_info"), expected.get("model_info"));
}

#[tokio::test]
async fn fallbacks_without_ids_use_their_own_models_and_credentials() {
    let core = SessionCore::build(r#"{"environment": {}}"#).unwrap();
    let wire: CallWire = serde_json::from_str(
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
    let wire: CallWire = serde_json::from_str(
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
