use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant as _};
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_models::decisions::Json;

use super::super::catalog::{ConfigCatalog, ConfigGrants};
use super::support;

const DEPLOYMENTS: &str = r#"
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://up.test/v1
      api_key: sk-up
      api_version: "2024-01-01"
    model_info:
      id: dep-1
  - model_name: azure-chat
    litellm_params:
      model: azure/gpt
"#;

fn configured() -> ConfigCatalog {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(DEPLOYMENTS)
    .unwrap();
    ConfigCatalog::from_config(&config)
}

#[test]
fn credentials_carry_the_model_and_its_connection_fields() {
    let catalog = configured();
    let credentials = catalog
        .credentials_with_provider("chat", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        credentials.get("model"),
        Some(&Json::Text(String::from("openai/gpt-4o")))
    );
    assert_eq!(
        credentials.get("custom_llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
    assert_eq!(
        credentials.get("api_base"),
        Some(&Json::Text(String::from("https://up.test/v1")))
    );
    assert_eq!(
        credentials.get("api_key"),
        Some(&Json::Text(String::from("sk-up")))
    );
    assert_eq!(
        credentials.get("api_version"),
        Some(&Json::Text(String::from("2024-01-01")))
    );
}

#[test]
fn credentials_match_the_deployment_id_before_the_model_name() {
    let catalog = configured();
    let by_id = catalog
        .credentials_with_provider("dep-1", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        by_id.get("model"),
        Some(&Json::Text(String::from("openai/gpt-4o")))
    );
    let by_name = catalog
        .credentials_with_provider("azure-chat", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        by_name.get("custom_llm_provider"),
        Some(&Json::Text(String::from("azure")))
    );
    assert_eq!(
        catalog.credentials_with_provider("missing", None).unwrap(),
        None
    );
}

#[test]
fn model_names_list_every_configured_deployment() {
    let catalog = configured();
    assert_eq!(
        catalog.model_names(None).unwrap(),
        vec![String::from("chat"), String::from("azure-chat")]
    );
}

#[test]
fn deployments_carry_their_model_info() {
    let catalog = configured();
    let deployments = catalog.deployments().unwrap();
    assert_eq!(deployments.len(), 2);
    assert_eq!(deployments[0].model_name, "chat");
    assert_eq!(
        deployments[0].model_info.get("id"),
        Some(&Json::Text(String::from("dep-1")))
    );
    assert_eq!(deployments[1].model_info.get("id"), None);
}

#[test]
fn resolved_model_info_uses_the_same_matching() {
    let catalog = configured();
    let info = catalog.resolved_model_info("dep-1").unwrap().unwrap();
    assert_eq!(info.get("id"), Some(&Json::Text(String::from("dep-1"))));
    assert_eq!(catalog.resolved_model_info("missing").unwrap(), None);
}

#[test]
fn model_access_groups_are_empty() {
    let catalog = configured();
    assert!(catalog.model_access_groups().unwrap().is_empty());
}

// B886's key grant over the caller's own key: a key restricted to another model is denied before any credentials
#[tokio::test]
async fn a_restricted_key_cannot_call_another_model() {
    let context = support::context(r#"{"models":["other"]}"#);
    let request: GrantRequest<'_, ConfigCatalog> = GrantRequest {
        model: "chat",
        llm_model_list: None,
        principal: &context.principal,
        router: None,
    };
    ConfigGrants.authorize(&request).await.unwrap_err();
}

#[tokio::test]
async fn an_unrestricted_key_can_call_the_model() {
    let context = support::context("{}");
    let request: GrantRequest<'_, ConfigCatalog> = GrantRequest {
        model: "chat",
        llm_model_list: None,
        principal: &context.principal,
        router: None,
    };
    ConfigGrants.authorize(&request).await.unwrap();
}
