use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret, SecretString};

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::openai_dispatch::OpenAi;
use crate::operation::OperationError;
use crate::provider::Provider;
use crate::provider::credentials::{Passed, Resolved, read_failure};

use super::{catalog, chat, deployment};

#[tokio::test]
async fn credentials_prepare_with_secrets_on_openai_equals_prepare() {
    let request = chat();
    let plain = Provider::OpenAi(OpenAi)
        .prepare(&request, &deployment(), &catalog())
        .expect("the plain prepare");
    let mut entry = deployment();

    let staged = Provider::OpenAi(OpenAi)
        .prepare_with_secrets(&request, &mut entry, &catalog())
        .await
        .expect("the staged prepare");

    assert_eq!(format!("{staged:?}"), format!("{plain:?}"));
    assert_eq!(entry.api_base, deployment().api_base);
}

#[test]
fn credentials_passed_reads_an_empty_base_and_key_as_unset() {
    let mut entry = deployment();
    entry.api_base.clear();
    entry.api_key = Some(SecretString::from(""));
    let empty = Passed::from(&entry);
    assert!(empty.api_base.is_none());
    assert!(empty.api_key.is_none());

    let set = deployment();
    let passed = Passed::from(&set);
    assert_eq!(passed.api_base, Some("http://127.0.0.1:9/v1"));
    assert_eq!(
        passed.api_key.map(ExposeSecret::expose_secret),
        Some("configured-key")
    );
}

// a family without its gateway runtime has no reader to ask, so the call stays as it came and prepare answers unavailable
#[tokio::test]
async fn credentials_groq_without_a_regional_runtime_reads_nothing() {
    let mut entry = deployment();
    entry.api_base.clear();
    entry.api_key = None;

    let outcome = Provider::HostedPlatform(HostedPlatform::Groq)
        .prepare_with_secrets(&chat(), &mut entry, &catalog())
        .await;

    assert!(matches!(
        outcome,
        Err(OperationError::UnavailableAdapter { .. })
    ));
    assert!(entry.api_base.is_empty());
    assert!(entry.api_key.is_none());
}

#[test]
fn credentials_apply_keeps_a_field_the_stage_left_unset_and_debug_hides_the_key() {
    let mut entry = deployment();
    let resolved = Resolved {
        api_key: Some(SecretString::from("sk-resolved")),
        api_base: None,
    };
    assert!(!format!("{resolved:?}").contains("sk-resolved"));

    resolved.apply(&mut entry);

    assert_eq!(entry.api_base, "http://127.0.0.1:9/v1");
    assert_eq!(
        entry.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-resolved")
    );
}

#[test]
fn credentials_read_failure_is_a_500_that_names_the_variable_only() {
    let OperationError::Provider { response } = read_failure(SecretTextError::NotText {
        name: String::from("GROQ_API_KEY"),
    }) else {
        panic!("a provider answer");
    };
    assert_eq!(response.status, 500);
    assert_eq!(
        String::from_utf8(response.body).expect("a text body"),
        "GROQ_API_KEY holds a boolean where a text value belongs"
    );
}
