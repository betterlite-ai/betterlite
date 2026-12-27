#![cfg(test)]

use std::sync::Arc;

use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use rstest::rstest;
use secrecy::SecretString;

use super::{
    CreateFineTuningJobCall, CreateTimeout, FineTuningCreate, FineTuningCreateError,
    FineTuningCreateTarget, ScriptFailure, Scripted, TimeoutValue, azure_target, base_call, secret,
    settings, text, vertex_target,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const AZURE_NAMES: [&str; 4] = [
    "AZURE_API_BASE",
    "AZURE_API_VERSION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
];

const AZURE_ENDPOINT: [&str; 2] = ["AZURE_API_BASE", "AZURE_API_VERSION"];

const VERTEX_NAMES: [&str; 3] = [
    "VERTEXAI_PROJECT",
    "VERTEXAI_LOCATION",
    "VERTEXAI_CREDENTIALS",
];

async fn create(
    service: &FineTuningCreate<Scripted>,
    call: &CreateFineTuningJobCall,
) -> Vec<FineTuningCreateTarget> {
    service.create(call).await.unwrap();
    service.dispatch.take_targets()
}

#[tokio::test]
async fn live_azure_hosted_key() {
    let reader = recording(&[("AZURE_API_KEY", "managed")]);
    let environment = [
        ("AZURE_API_BASE", "https://azure.test"),
        ("AZURE_API_VERSION", "2024-06-01"),
        ("AZURE_API_KEY", "local"),
    ];
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets: managed(&reader, &["AZURE_API_KEY"], &environment),
    };
    let target = azure_target(create(&service, &base_call("azure")).await);
    assert_eq!(target.api_base.as_deref(), Some("https://azure.test"));
    assert_eq!(target.api_version.as_deref(), Some("2024-06-01"));
    assert_eq!(target.api_key.as_ref().map(secret), Some("managed"));
    assert_eq!(reads(&reader), ["AZURE_API_KEY"]);
    service
        .secrets
        .environment
        .lock()
        .await
        .insert("AZURE_API_VERSION".to_owned(), "2025-01-01".to_owned());
    let next = azure_target(create(&service, &base_call("azure")).await);
    assert_eq!(next.api_version.as_deref(), Some("2025-01-01"));
    assert_eq!(reads(&reader), ["AZURE_API_KEY", "AZURE_API_KEY"]);
}

#[tokio::test]
async fn live_azure_unset_order() {
    let reader = recording(&[]);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let target = azure_target(create(&service, &base_call("azure")).await);
    assert_eq!(target.api_base, None);
    assert_eq!(target.api_version, None);
    assert!(target.api_key.is_none());
    assert_eq!(reads(&reader), AZURE_NAMES);
}

#[tokio::test]
async fn live_azure_rotated_key() {
    let reader = recording(&[
        ("AZURE_OPENAI_API_KEY", "first"),
        ("AZURE_API_KEY", "other"),
    ]);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let mut call = base_call("azure");
    call.params.api_base = Some("https://call.test".to_owned());
    call.params.api_version = Some("2025-01-01".to_owned());
    let first = azure_target(create(&service, &call).await);
    assert_eq!(first.api_key.as_ref().map(secret), Some("first"));
    assert_eq!(first.api_base.as_deref(), Some("https://call.test"));
    assert_eq!(first.api_version.as_deref(), Some("2025-01-01"));
    answer(&reader, "AZURE_OPENAI_API_KEY", "second");
    let second = azure_target(create(&service, &call).await);
    assert_eq!(second.api_key.as_ref().map(secret), Some("second"));
    assert_eq!(
        reads(&reader),
        ["AZURE_OPENAI_API_KEY", "AZURE_OPENAI_API_KEY"]
    );
}

#[rstest]
#[case::request(Some("request"), Some("global"), Some("azure"), "request", &AZURE_ENDPOINT)]
#[case::global(None, Some("global"), Some("azure"), "global", &AZURE_ENDPOINT)]
#[case::azure(None, None, Some("azure"), "azure", &AZURE_ENDPOINT)]
#[case::empty(Some(""), None, None, "managed", &AZURE_NAMES)]
#[tokio::test]
async fn live_azure_key_precedence(
    #[case] request: Option<&str>,
    #[case] global: Option<&str>,
    #[case] azure: Option<&str>,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = recording(&[("AZURE_API_KEY", "managed")]);
    let mut configured = settings();
    configured.api_key = global.map(SecretString::from);
    configured.azure_key = azure.map(SecretString::from);
    let mut call = base_call("azure");
    call.params.api_key = request.map(SecretString::from);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: configured,
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let target = azure_target(create(&service, &call).await);
    assert_eq!(target.api_key.as_ref().map(secret), Some(expected));
    assert_eq!(reads(&reader), names);
}

#[rstest]
#[case::empty("")]
#[case::boolean("True")]
#[tokio::test]
async fn live_skips_unusable_key(#[case] primary: &str) {
    let reader = recording(&[
        ("AZURE_OPENAI_API_KEY", primary),
        ("AZURE_API_KEY", "alternate"),
    ]);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let target = azure_target(create(&service, &base_call("azure")).await);
    assert_eq!(target.api_key.as_ref().map(secret), Some("alternate"));
    assert_eq!(reads(&reader), AZURE_NAMES);
}

#[tokio::test]
async fn live_vertex_order_and_rotation() {
    let reader = recording(&[
        ("VERTEXAI_PROJECT", "project"),
        ("VERTEXAI_CREDENTIALS", "credentials"),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let environment = Arc::clone(&secrets.environment);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets,
    };
    let call = base_call("vertex_ai");
    environment
        .lock()
        .await
        .insert("VERTEXAI_LOCATION".to_owned(), "west".to_owned());
    let target = vertex_target(create(&service, &call).await);
    assert_eq!(target.vertex_project.as_deref(), Some("project"));
    assert_eq!(target.vertex_location.as_deref(), Some("west"));
    assert_eq!(
        target.vertex_credentials.as_ref().map(secret),
        Some("credentials")
    );
    assert_eq!(reads(&reader), VERTEX_NAMES);
    environment
        .lock()
        .await
        .insert("VERTEXAI_LOCATION".to_owned(), "east".to_owned());
    answer(&reader, "VERTEXAI_CREDENTIALS", "rotated");
    let next = vertex_target(create(&service, &call).await);
    assert_eq!(next.vertex_location.as_deref(), Some("east"));
    assert_eq!(
        next.vertex_credentials.as_ref().map(secret),
        Some("rotated")
    );
}

#[tokio::test]
async fn live_vertex_supplied() {
    let reader = recording(&[]);
    let mut configured = settings();
    configured.vertex_project = Some("global".to_owned());
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: configured,
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let mut call = base_call("vertex_ai");
    call.params.vertex_location = Some("region".to_owned());
    call.params.vertex_credentials = Some(SecretString::from("provided"));
    let target = vertex_target(create(&service, &call).await);
    assert_eq!(target.vertex_project.as_deref(), Some("global"));
    assert_eq!(target.vertex_location.as_deref(), Some("region"));
    assert_eq!(
        target.vertex_credentials.as_ref().map(secret),
        Some("provided")
    );
    assert!(reads(&reader).is_empty());
}

#[tokio::test]
async fn live_skips_other_providers() {
    let reader = recording(&[]);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    service.create(&base_call("openai")).await.unwrap();
    let error = service.create(&base_call("other")).await.unwrap_err();
    assert!(matches!(error, FineTuningCreateError::Unsupported { .. }));
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::azure("azure", &AZURE_NAMES)]
#[case::vertex("vertex_ai", &VERTEX_NAMES)]
#[tokio::test]
async fn live_before_job_validation(#[case] provider: &str, #[case] names: &[&str]) {
    let reader = recording(&[]);
    let service = FineTuningCreate {
        dispatch: Scripted::default(),
        settings: settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let mut call = base_call(provider);
    call.params.timeout = Some(CreateTimeout::Plain(TimeoutValue::String("bad".to_owned())));
    let timeout = service.create(&call).await.unwrap_err();
    assert!(matches!(timeout, FineTuningCreateError::Timeout(_)));
    assert!(reads(&reader).is_empty());
    call.params.timeout = None;
    call.integrations = Some(vec![text("slack")]);
    let invalid = service.create(&call).await.unwrap_err();
    assert!(matches!(invalid, FineTuningCreateError::Data(_)));
    assert_eq!(reads(&reader), names);
    assert!(service.dispatch.calls.lock().unwrap().is_empty());
}

#[test]
fn live_create_lookup_error() {
    let error = FineTuningCreateError::<ScriptFailure>::from(LiveChainError::Lookup {
        name: "VERTEXAI_CREDENTIALS",
        source: SecretLookupError::EnvironmentVariableMissing {
            name: "internal".to_owned(),
        },
    });
    assert!(matches!(error, FineTuningCreateError::Secret(_)));
    assert!(error.unsupported_provider().is_none());
    assert!(error.to_string().contains("VERTEXAI_CREDENTIALS"));
}
