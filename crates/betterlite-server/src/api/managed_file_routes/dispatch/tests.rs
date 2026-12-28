#![cfg(test)]

use std::time::{Duration, UNIX_EPOCH};

use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_provider::api::file_contracts::config::{BaseFilesConfig as _, FileParams};
use betterlite_vertex::studio_files::RequestParams;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::native::deployment;
use super::super::tests::gateway;
use super::{FileProviderConfig, FineTuningTimeout, Resource, cloud};

#[tokio::test]
async fn vertex_uses_deployment_credentials() {
    let (server, _) = gateway("");
    let unsupported = r#"{"type":"gdch_service_account"}"#;
    let values = [
        ("gcs_bucket_name", "bucket"),
        ("vertex_project", "p"),
        ("vertex_location", "us-central1"),
        ("vertex_credentials", unsupported),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), SecretString::from(value)))
    .collect();
    let trusted = TrustedCredentials { values };
    let key = SecretString::from("key");
    let resource = Resource {
        server: &server,
        now: || UNIX_EPOCH,
        id: "gs://bucket/litellm-vertex-files/f",
        params: DeleteParams {
            api_key: Some(&key),
            api_base: None,
            credentials: Some(&trusted),
        },
        deadline: Duration::from_secs(5),
    };
    let (url, options) = cloud::vertex_request(&resource).unwrap();
    assert_eq!(
        url,
        "https://storage.googleapis.com/storage/v1/b/bucket/o/litellm-vertex-files%2Ff"
    );
    assert!(options.api_base.is_none());
    assert!(options.api_version.is_none());
    assert!(options.api_key.is_none());
    assert!(options.organization.is_none());
    assert_eq!(options.vertex_project.as_deref(), Some("p"));
    assert_eq!(options.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!(
        options.vertex_credentials.as_ref().unwrap().expose_secret(),
        unsupported
    );
    let failure = cloud::vertex_headers(&server, Some(&key), &options)
        .await
        .unwrap_err();
    assert_eq!(failure.code, "500");
    assert!(failure.message.contains("gdch_service_account"));
}

#[tokio::test]
async fn manus_uses_global_credentials() {
    let (server, _) =
        gateway("litellm_settings: {api_base: 'https://mock.test/v1', api_key: sk-global}");
    let resource = Resource {
        server: &server,
        now: || UNIX_EPOCH,
        id: "f",
        params: DeleteParams {
            api_key: None,
            api_base: None,
            credentials: None,
        },
        deadline: Duration::from_secs(5),
    };
    let config = resource.manus_config();
    let (url, _) = config
        .transform_delete_file_request("f", &FileParams::new(), &FileParams::new())
        .await
        .unwrap();
    assert_eq!(url, "https://mock.test/v1/files/f");
    assert_eq!(config.globals.api_key.unwrap().expose_secret(), "sk-global");
    assert_eq!(
        config.globals.api_base.as_deref(),
        Some("https://mock.test/v1")
    );
    assert!(config.globals.xai_key.is_none());
    assert!(config.globals.inception_key.is_none());
    assert!(config.globals.lemonade_key.is_none());
}

#[rstest]
#[case::xai(FileProviderConfig::Xai, "xai")]
#[case::mistral(FileProviderConfig::Mistral, "mistral")]
fn native_provider_deployment(#[case] config: FileProviderConfig, #[case] name: &str) {
    let key = SecretString::from("sk-local");
    let params = RequestParams {
        api_key: Some(key),
        api_base: Some("https://mock.test".to_owned()),
    };
    let target = deployment(config, &params, FineTuningTimeout::Seconds(10.0)).unwrap();
    assert_eq!(target.model_group, name);
    assert_eq!(target.api_key.unwrap().expose_secret(), "sk-local");
}
