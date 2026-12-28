#![cfg(test)]

use tokio::sync::OnceCell;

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
    let catalog = DeleteCatalog {
        view: ConfigCatalog {
            router: server.shared.router.get().unwrap(),
        },
        server: &server,
        provider: Some("azure"),
        trusted: OnceCell::new(),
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

const NAMED_CREDENTIALS: &str = "model_list:
  - model_name: deploy
    model_info: {id: active}
    litellm_params: {model: bedrock/files, litellm_credential_name: current}
credential_list:
  - credential_name: current
    credential_info: {}
    credential_values:
      api_key: selected-key
      allow_legacy_cloud_file_ids: true
      aws_session_duration: 900
      aws_session_tags: [{Key: team, Value: files}]
      vertex_credentials: {type: service_account}
  - credential_name: other
    credential_info: {}
    credential_values: {azure_ad_token: other-token}
";

#[tokio::test]
async fn selected_secrets_only() {
    let (server, _) = gateway(NAMED_CREDENTIALS);
    let router = server.shared.router.get().unwrap();
    let catalog = DeleteCatalog {
        view: ConfigCatalog { router },
        server: &server,
        provider: None,
        trusted: OnceCell::new(),
    };
    let fields = catalog
        .credentials_with_provider("deploy", None)
        .unwrap()
        .unwrap();
    assert!(!fields.contains_key("api_key"));
    let trusted = catalog.trusted.into_inner().unwrap();
    let values = &trusted.values;
    assert!(!values.contains_key("azure_ad_token"));
    let value = |name: &str| values.get(name).unwrap().expose_secret();
    assert_eq!(value("api_key"), "selected-key");
    assert_eq!(value("allow_legacy_cloud_file_ids"), "true");
    assert_eq!(value("aws_session_duration"), "900");
    assert_eq!(
        value("aws_session_tags"),
        r#"[{"Key":"team","Value":"files"}]"#
    );
    assert_eq!(value("vertex_credentials"), r#"{"type":"service_account"}"#);
    assert!(!format!("{trusted:?}").contains("selected-key"));
}
