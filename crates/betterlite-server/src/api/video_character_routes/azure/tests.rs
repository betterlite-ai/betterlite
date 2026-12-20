#![cfg(test)]

use crate::routes::tests::{empty_config, state_for};
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_models::decisions::{Extra, Json};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

#[rstest]
#[case::principal(Some("tenant"), Some("secret"), None, None, true)]
#[case::password(None, None, Some("user"), Some("pass"), true)]
#[case::no_tenant(None, Some("secret"), None, None, false)]
#[case::no_secret(Some("tenant"), None, None, None, false)]
#[case::no_password(None, None, Some("user"), None, false)]
#[case::no_user(None, None, None, Some("pass"), false)]
fn entra_sources(
    #[case] tenant: Option<&str>,
    #[case] secret: Option<&str>,
    #[case] user: Option<&str>,
    #[case] password: Option<&str>,
    #[case] enabled: bool,
) {
    let params = EntraParams {
        azure_ad_token: None,
        tenant_id: tenant.map(str::to_owned),
        client_id: Some("app".to_owned()),
        client_secret: secret.map(SecretString::from),
        azure_scope: Some("scope".to_owned()),
        azure_username: user.map(str::to_owned),
        azure_password: password.map(SecretString::from),
    };
    let mut credentials = params.deployment_settings(&BTreeMap::new());
    let environment = super::variables(&credentials, &BTreeMap::new());
    assert_eq!(environment.get("AZURE_CLIENT_ID").unwrap(), "app");
    assert_eq!(environment.get("AZURE_SCOPE").unwrap(), "scope");
    assert_eq!(
        environment.get("AZURE_TENANT_ID").map(String::as_str),
        tenant
    );
    assert_eq!(
        environment.get("AZURE_CLIENT_SECRET").map(String::as_str),
        secret
    );
    assert_eq!(environment.get("AZURE_USERNAME").map(String::as_str), user);
    assert_eq!(
        environment.get("AZURE_PASSWORD").map(String::as_str),
        password
    );
    assert_eq!(
        super::provider(&credentials, &environment).is_some(),
        enabled
    );
    credentials.client_id = None;
    assert!(super::provider(&credentials, &environment).is_none());
}

#[tokio::test]
async fn request_key_wins() {
    let server = state_for(&empty_config());
    let key = SecretString::from("deployment");
    let fields = Extra::from([
        ("api_key".to_owned(), Json::Text("request".to_owned())),
        ("azure_ad_token".to_owned(), Json::Text("token".to_owned())),
    ]);
    let headers = super::headers(&server, None, Some(&key), &fields).unwrap();
    assert_eq!(headers.get("api-key").unwrap().expose_secret(), "request");
    assert!(!headers.contains_key("Authorization"));
}

#[tokio::test]
async fn direct_token() {
    let mut config = empty_config();
    config.sections.resource_sdk_settings.azure_ad_token = Some(SecretString::from("env"));
    let server = state_for(&config);
    let headers = super::headers(&server, None, None, &Extra::new()).unwrap();
    assert_eq!(
        headers.get("Authorization").unwrap().expose_secret(),
        "Bearer env"
    );
}

#[tokio::test]
async fn unavailable_exchange() {
    let server = state_for(&empty_config());
    let fields = Extra::from([
        (
            "azure_ad_token".to_owned(),
            Json::Text("oidc/source".to_owned()),
        ),
        ("tenant_id".to_owned(), Json::Text("tenant".to_owned())),
        ("client_id".to_owned(), Json::Text("client".to_owned())),
    ]);
    let error = super::headers(&server, None, None, &fields).unwrap_err();
    assert!(error.to_string().contains("credentials cannot be resolved"));
    assert!(!error.to_string().contains("oidc/source"));
}

#[test]
fn sovereign_authority_and_proxy() {
    let mut credentials = EntraParams::default().deployment_settings(&BTreeMap::new());
    credentials.client_id = Some("deployment".to_owned());
    credentials.client_secret = Some(SecretString::from("secret"));
    credentials.tenant_id = Some("tenant".to_owned());
    let original = BTreeMap::from([
        (
            "AZURE_AUTHORITY_HOST".to_owned(),
            "https://login.microsoftonline.us".to_owned(),
        ),
        ("HTTPS_PROXY".to_owned(), "http://proxy.example".to_owned()),
        ("AZURE_CLIENT_ID".to_owned(), "ambient".to_owned()),
        (
            "AZURE_CREDENTIAL".to_owned(),
            "ManagedIdentityCredential".to_owned(),
        ),
    ]);
    let provider = super::provider(&credentials, &original).unwrap();
    let env = &provider.0.environment;
    assert_eq!(
        env.get("AZURE_AUTHORITY_HOST"),
        original.get("AZURE_AUTHORITY_HOST")
    );
    assert_eq!(env.get("HTTPS_PROXY"), original.get("HTTPS_PROXY"));
    assert_eq!(env.get("AZURE_CLIENT_ID").unwrap(), "deployment");
    assert_eq!(
        env.get("AZURE_CREDENTIAL").unwrap(),
        "DefaultAzureCredential"
    );
    assert_eq!(original.get("AZURE_CLIENT_ID").unwrap(), "ambient");
}
