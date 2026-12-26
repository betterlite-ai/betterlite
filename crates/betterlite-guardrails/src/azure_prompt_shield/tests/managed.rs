use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::support::params;
use crate::azure_prompt_shield::error::PromptShieldError;
use crate::azure_prompt_shield::guardrail::AzurePromptShieldGuardrail;

const KEY_NAME: &str = "AZURE_SHIELD_KEY";

fn hosted_reader(answer: &str) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY_NAME.to_owned(), answer.to_owned());
    reader
}

#[tokio::test]
async fn an_environ_key_with_a_hosted_name_reads_the_manager() {
    let reader = hosted_reader("vault-key");
    let environment = BTreeMap::from([(KEY_NAME.to_owned(), "map-key".to_owned())]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY_NAME.to_owned()]),
        Arc::new(AsyncMutex::new(environment)),
    );
    let mut shield = params("http://127.0.0.1:1");
    shield.api_key = SecretString::from(format!("os.environ/{KEY_NAME}"));
    let guardrail = AzurePromptShieldGuardrail::new(shield, &secrets)
        .await
        .unwrap();
    assert_eq!(guardrail.transport.api_key.expose_secret(), "vault-key");
    assert_eq!(*reader.reads.lock().unwrap(), [KEY_NAME]);
}

#[rstest]
#[case::empty("")]
#[case::blank("   ")]
#[tokio::test]
async fn a_blank_manager_answer_keeps_the_unset_error(#[case] answer: &str) {
    let reader = hosted_reader(answer);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY_NAME.to_owned()]),
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    );
    let mut shield = params("http://127.0.0.1:1");
    shield.api_key = SecretString::from(format!("os.environ/{KEY_NAME}"));
    let error = AzurePromptShieldGuardrail::new(shield, &secrets)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, PromptShieldError::UnsetSecret { reference } if reference == "os.environ/AZURE_SHIELD_KEY"),
        "{error}"
    );
    assert_eq!(*reader.reads.lock().unwrap(), [KEY_NAME]);
}
