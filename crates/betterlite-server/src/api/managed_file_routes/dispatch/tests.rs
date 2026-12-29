#![cfg(test)]

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::OnceCell;

use crate::api::batch_create_route::tests::{seen_lines, upstream};
use axum::http::StatusCode;
use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_core::api::resource_sdk_settings::ResourceSdkRequestOptions;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_provider::api::file_contracts::config::{BaseFilesConfig as _, FileParams};
use betterlite_vertex::studio_files::RequestParams;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::native::SYSTEM;
use super::super::native::{AdapterError, deployment};
use super::super::tests::gateway;
use super::super::{DeleteState, ServerState};
use super::{ClientKind, Fields, ProviderCall, Providers, Target, UploadTarget, execute};
use super::{FileProviderConfig, FineTuningTimeout, Resource, cloud};
use crate::app::inference::pre_call::pre_call_step;
use betterlite_core::api::file_provider_write::FileWriteProviders as _;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{CreatePurpose, FileCreate, FileUpload};
use indexmap::IndexMap;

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
    assert_vertex_options(&options, unsupported);
    let failure = cloud::vertex_headers(&server, Some(&key), &options)
        .await
        .unwrap_err();
    assert_eq!(failure.code, "500");
    assert!(failure.message.contains("gdch_service_account"));
}

fn assert_vertex_options(options: &ResourceSdkRequestOptions, unsupported: &str) {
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

#[test]
fn native_error_status() {
    let source = DispatchError::Rejected {
        status: 429,
        error_type: "rate_limit_error".to_owned(),
        param: None,
        code: "429".to_owned(),
        message: "slow down".to_owned(),
    };
    let error = AdapterError::from(source);
    assert!(matches!(
        &error,
        AdapterError::Dispatch(DispatchError::Rejected { status: 429, .. })
    ));
    let FilesError::Status(details) = FilesError::from(error) else {
        panic!("expected provider status")
    };
    assert_eq!(details.status, 429);
    assert_eq!(details.message, "slow down");
    assert!(details.param.is_none());
    assert!(details.error_type.is_none());
    let FilesError::Status(fallback) = FilesError::from(AdapterError::Reply) else {
        panic!("expected a missing status to default to 500")
    };
    assert_eq!(fallback.status, 500);
}

#[tokio::test]
async fn signing_uses_injected_time() {
    let (base, seen, _tasks) = upstream(StatusCode::NO_CONTENT, "").await;
    let (server, _) = gateway("");
    let settings = [
        ("s3_endpoint_url", base.trim_end_matches("/v1")),
        ("s3_bucket_name", "allowed"),
        ("s3_region_name", "us-east-1"),
        ("s3_access_key_id", "akid"),
        ("s3_secret_access_key", "secret"),
    ];
    let values = settings
        .into_iter()
        .map(|(key, value)| (key.to_owned(), SecretString::from(value)))
        .collect();
    let trusted = TrustedCredentials { values };
    let resource = Resource {
        server: &server,
        id: "s3://allowed/litellm-bedrock-files/f",
        now: || UNIX_EPOCH,
        params: DeleteParams {
            api_key: None,
            api_base: None,
            credentials: Some(&trusted),
        },
        deadline: Duration::from_secs(5),
    };
    let result = cloud::bedrock(&resource).await.unwrap();
    assert!(result.deleted);
    assert_eq!(result.id, resource.id);
    let lines = seen_lines(&seen);
    assert!(
        lines
            .first()
            .unwrap()
            .contains("Credential=akid/19700101/us-east-1/s3/aws4_request")
    );
}

#[rstest]
#[case::unsupported("cohere", "400")]
#[case::unknown("not-a-provider", "500")]
#[tokio::test]
async fn invalid_delete_provider(#[case] provider: &str, #[case] code: &str) {
    let (server, _) = gateway("");
    let target = Target {
        file_id: "f".to_owned(),
        provider: provider.to_owned(),
        trusted: None,
    };
    let Err(failure) = execute(&delete_state(server), SYSTEM, target, &Fields::new()).await else {
        panic!("this provider cannot delete files")
    };
    assert_eq!(failure.code, code);
    assert!(failure.message.contains(provider));
}

#[tokio::test]
async fn delete_provider_refuses_upload() {
    let (server, _) = gateway("");
    let state = delete_state(server);
    let providers = Providers(&state, SYSTEM);
    let call = ProviderCall {
        api_base: None,
        api_version: None,
        api_key: None,
        mode: ClientKind::Asynchronous,
        organization: None,
        timeout: FineTuningTimeout::Seconds(10.0),
        max_retries: None,
    };
    let data = FileCreate {
        file: FileUpload {
            filename: None,
            content_type: None,
            data: Vec::new(),
        },
        purpose: CreatePurpose::Batch,
        expires_after: None,
        extra_headers: IndexMap::new(),
        extra_body: IndexMap::new(),
        timeout: None,
    };
    let error = providers
        .upload(UploadTarget::OpenAi { call, data })
        .await
        .unwrap_err();
    assert_eq!(error.code, "500");
    assert!(error.message.contains("cannot upload"));
}

pub(super) fn delete_state(server: Arc<ServerState>) -> Arc<DeleteState> {
    let step = pre_call_step(&server);
    Arc::new(DeleteState {
        step,
        server,
        azure: OnceCell::new(),
    })
}
