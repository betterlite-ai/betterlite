#![cfg(test)]

use secrecy::ExposeSecret as _;

use super::all;
use crate::completion::convert::CallWire;
use crate::completion::session::SessionCore;
use crate::completion::setup::global_credentials;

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
