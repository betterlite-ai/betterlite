use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog as _;
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant as _};
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use secrecy::ExposeSecret as _;

use super::super::catalog::{ConfigCatalog, ContentGrants};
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
  - model_name: plain
    litellm_params:
      model: gpt-4o
"#;

fn configured() -> ConfigCatalog {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(DEPLOYMENTS)
    .unwrap();
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    ConfigCatalog {
        router: Arc::new(ProxyRouter::build(parts).unwrap()),
    }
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
    assert_eq!(credentials.get("api_key"), None);
    assert_eq!(
        catalog
            .provider_secret("chat", None)
            .map(|secret| secret.expose_secret().to_owned()),
        Some(String::from("sk-up"))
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
        vec![
            String::from("chat"),
            String::from("azure-chat"),
            String::from("plain")
        ]
    );
}

// LiteLLM restores the provider from the model prefix and a bare model name defaults to openai
#[test]
fn a_bare_model_name_defaults_to_openai() {
    let catalog = configured();
    let credentials = catalog
        .credentials_with_provider("plain", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        credentials.get("custom_llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
}

// the router keeps the resolved api_key, and neither the catalog rows nor the credential fields carry it
#[test]
fn configured_api_keys_stay_in_the_router() {
    let catalog = configured();
    assert_eq!(
        catalog.router.catalog_snapshot().models[0]
            .litellm_params
            .get("api_key"),
        Some(&Json::Text(String::from("sk-up")))
    );
    let exposed = catalog.deployments().unwrap();
    assert_eq!(exposed[0].model_info.get("api_key"), None);
    let credentials = catalog
        .credentials_with_provider("dep-1", None)
        .unwrap()
        .unwrap();
    assert_eq!(credentials.get("api_key"), None);
}

#[test]
fn provider_secrets_follow_the_selected_deployment() {
    let catalog = configured();
    let secret = catalog.provider_secret("chat", None).unwrap();
    assert_eq!(secret.expose_secret(), "sk-up");
    assert!(catalog.provider_secret("missing", None).is_none());
}

#[test]
fn deployments_carry_their_model_info() {
    let catalog = configured();
    let deployments = catalog.deployments().unwrap();
    assert_eq!(deployments.len(), 3);
    assert_eq!(deployments[0].model_name, "chat");
    assert_eq!(
        deployments[0].model_info.get("id"),
        Some(&Json::Text(String::from("dep-1")))
    );
    assert!(matches!(
        deployments[1].model_info.get("id"),
        Some(Json::Text(_))
    ));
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
    let grants = ContentGrants::Configured {
        max_recurse_depth: 100,
    };
    grants.authorize(&request).await.unwrap_err();
}

// the production recursion limit, not zero, lets the resolved check reach the key's permissions
#[tokio::test]
async fn an_unrestricted_key_can_call_the_model() {
    let context = support::context("{}");
    let request: GrantRequest<'_, ConfigCatalog> = GrantRequest {
        model: "chat",
        llm_model_list: None,
        principal: &context.principal,
        router: None,
    };
    let grants = ContentGrants::Configured {
        max_recurse_depth: 100,
    };
    grants.authorize(&request).await.unwrap();
}

// a stale index is the router's own internal server error, not a missing model
#[test]
fn a_stale_catalog_row_is_a_500() {
    let catalog = configured();
    let router = &catalog.router;
    let mut snapshot = router.catalog_snapshot().as_ref().clone();
    snapshot.models.clear();
    *router.catalog.write().unwrap() = Arc::new(snapshot);
    let error = catalog
        .credentials_with_provider("dep-1", None)
        .unwrap_err();
    assert_eq!(error.code, "500");
    assert_eq!(error.error_type, "internal_server_error");
}

// the grant reads the configured limit: a zero limit stops before the key's permissions are examined
#[tokio::test]
async fn a_zero_recursion_limit_rejects_the_model() {
    let context = support::context("{}");
    let request: GrantRequest<'_, ConfigCatalog> = GrantRequest {
        model: "chat",
        llm_model_list: None,
        principal: &context.principal,
        router: None,
    };
    let grants = ContentGrants::Configured {
        max_recurse_depth: 0,
    };
    let error = grants.authorize(&request).await.unwrap_err();
    assert!(
        error.message.contains("max fallback depth"),
        "{}",
        error.message
    );
}

#[test]
fn access_groups_read_the_router_snapshot() {
    let catalog = configured();
    let router = &catalog.router;
    let mut snapshot = router.catalog_snapshot().as_ref().clone();
    snapshot.models[0].model_info.insert(
        String::from("access_groups"),
        Json::List(vec![Json::Text(String::from("files"))]),
    );
    *router.catalog.write().unwrap() = Arc::new(snapshot);
    let groups = catalog.model_access_groups().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups["files"], ["chat"]);
}
