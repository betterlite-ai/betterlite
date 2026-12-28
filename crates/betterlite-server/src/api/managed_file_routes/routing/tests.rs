#![cfg(test)]

use std::sync::OnceLock;

use betterlite_core::api::file_credentials::catalog::CredentialCatalog as _;
use betterlite_core::api::model_credentials::CredentialSource as _;
use secrecy::ExposeSecret as _;

use super::super::tests::gateway;
use super::{ConfigCatalog, DeleteCatalog};

#[tokio::test]
async fn catalog_grants_and_secrets() {
    let (server, _) = gateway(
        "model_list:
  - model_name: chat
    model_info: {id: first}
    litellm_params: {model: azure/gpt-4o, api_base: https://first.example, azure_ad_token: first-token}
  - model_name: chat
    model_info: {id: second, access_groups: [files]}
    litellm_params:
      model: azure/gpt-4o
      api_base: https://example.test
      azure_ad_token: second-token
      tenant_id: tenant
      client_id: client
      client_secret: confidential
      azure_password: password
      gcs_bucket_name: allowed
      allow_legacy_cloud_file_ids: true
",
    );
    let original = server.shared.router.get().unwrap().catalog_snapshot();
    let catalog = DeleteCatalog {
        view: ConfigCatalog {
            router: server.shared.router.get().unwrap(),
        },
        server: &server,
        original: Some(&original),
        provider: Some("azure"),
        trusted: OnceLock::new(),
    };
    let groups = catalog.model_access_groups().unwrap();
    assert_eq!(groups.get("files").unwrap().as_slice(), ["chat"]);
    let deployments = catalog.deployments().unwrap();
    assert_eq!(deployments.len(), 2);
    let info = catalog.resolved_model_info("second").unwrap().unwrap();
    assert_eq!(info, deployments.last().unwrap().model_info);
    let fields = catalog
        .credentials_with_provider("second", Some("team"))
        .unwrap()
        .unwrap();
    assert!(fields.contains_key("api_base"));
    assert!(!fields.contains_key("azure_ad_token"));
    assert!(!fields.contains_key("azure_password"));
    assert!(!fields.contains_key("client_secret"));
    let trusted = catalog.trusted.into_inner().unwrap();
    assert_eq!(
        trusted
            .values
            .get("azure_ad_token")
            .unwrap()
            .expose_secret(),
        "second-token"
    );
    assert_eq!(
        trusted
            .values
            .get("gcs_bucket_name")
            .unwrap()
            .expose_secret(),
        "allowed"
    );
    assert!(!trusted.values.contains_key("allow_legacy_cloud_file_ids"));
}

#[tokio::test]
async fn selected_secrets_only() {
    let (server, _) = gateway(
        "model_list:
  - model_name: deploy
    model_info: {id: active}
    litellm_params: {model: bedrock/files, litellm_credential_name: current}
credential_list:
  - credential_name: current
    credential_info: {}
    credential_values:
      api_key: selected-key
      allow_legacy_cloud_file_ids: true
      aws_session_tags: [{Key: team, Value: files}]
  - credential_name: other
    credential_info: {}
    credential_values: {azure_ad_token: other-token}
",
    );
    let router = server.shared.router.get().unwrap();
    let original = router.catalog_snapshot();
    let catalog = DeleteCatalog {
        view: ConfigCatalog { router },
        server: &server,
        original: Some(&original),
        provider: None,
        trusted: OnceLock::new(),
    };
    let fields = catalog
        .credentials_with_provider("deploy", None)
        .unwrap()
        .unwrap();
    assert!(!fields.contains_key("api_key"));
    let trusted = catalog.trusted.into_inner().unwrap();
    let values = &trusted.values;
    assert!(!values.contains_key("azure_ad_token"));
    assert_eq!(
        values.get("api_key").unwrap().expose_secret(),
        "selected-key"
    );
    assert_eq!(
        values
            .get("allow_legacy_cloud_file_ids")
            .unwrap()
            .expose_secret(),
        "true"
    );
    let tags = values.get("aws_session_tags").unwrap().expose_secret();
    assert!(tags.starts_with('['));
    assert!(tags.contains("files"));
    assert!(!format!("{trusted:?}").contains("selected-key"));
}
