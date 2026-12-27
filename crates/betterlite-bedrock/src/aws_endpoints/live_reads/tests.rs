#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::ExposeSecret;
use tokio::sync::Mutex as AsyncMutex;

use super::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_REGION, AWS_REGION_NAME, AwsRead,
    AwsReadError, read_environment,
};

mod mantle;

const EVERY_READ: [AwsRead; 3] = [
    AwsRead::RegionNames,
    AwsRead::BearerToken,
    AwsRead::RuntimeEndpoint,
];

fn shared_map(pairs: &[(&str, &str)]) -> Arc<AsyncMutex<BTreeMap<String, String>>> {
    let map = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Arc::new(AsyncMutex::new(map))
}

fn answering(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
    reader
}

fn reads_of(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn every_name_answered() -> Arc<RecordingReader> {
    answering(&[
        (AWS_REGION_NAME, "eu-west-1"),
        (AWS_REGION, "eu-central-1"),
        (AWS_BEARER_TOKEN_BEDROCK, "managed-bearer"),
        (AWS_BEDROCK_RUNTIME_ENDPOINT, "https://runtime.example"),
    ])
}

#[tokio::test]
async fn live_reads_every_name_in_the_given_order() {
    let reader = every_name_answered();
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &EVERY_READ)
        .await
        .expect("every name reads");
    assert_eq!(
        reads_of(&reader),
        [
            AWS_REGION_NAME,
            AWS_REGION,
            AWS_BEARER_TOKEN_BEDROCK,
            AWS_BEDROCK_RUNTIME_ENDPOINT
        ]
    );
    assert_eq!(environment.region_name.as_deref(), Some("eu-west-1"));
    assert_eq!(environment.region.as_deref(), Some("eu-central-1"));
    assert_eq!(
        environment.runtime_endpoint.as_deref(),
        Some("https://runtime.example")
    );
    assert_eq!(
        environment
            .bearer_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("managed-bearer")
    );
}

#[tokio::test]
async fn live_reads_leave_an_unlisted_name_unread() {
    let reader = every_name_answered();
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &[AwsRead::RegionNames, AwsRead::RuntimeEndpoint])
        .await
        .expect("the listed names read");
    assert!(
        !reads_of(&reader)
            .iter()
            .any(|name| name == AWS_BEARER_TOKEN_BEDROCK)
    );
    assert!(environment.bearer_token.is_none());
    assert_eq!(environment.region_name.as_deref(), Some("eu-west-1"));
}

#[tokio::test]
async fn live_reads_drop_a_boolean_region() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: shared_map(&[(AWS_REGION, "true")]),
    };
    let environment = read_environment(&secrets, &[AwsRead::RegionNames])
        .await
        .expect("the region names read");
    assert!(environment.region.is_none());
    assert!(environment.region_name.is_none());
}

#[tokio::test]
async fn live_reads_keep_an_empty_region_name_and_drop_an_empty_bearer() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: shared_map(&[(AWS_REGION_NAME, ""), (AWS_BEARER_TOKEN_BEDROCK, "")]),
    };
    let environment = read_environment(&secrets, &EVERY_READ)
        .await
        .expect("every name reads");
    assert_eq!(environment.region_name.as_deref(), Some(""));
    assert!(environment.bearer_token.is_none());
}

#[tokio::test]
async fn live_reads_ask_the_manager_only_for_its_hosted_keys() {
    let reader = answering(&[(AWS_BEARER_TOKEN_BEDROCK, "vault-bearer")]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![AWS_BEARER_TOKEN_BEDROCK.to_owned()]),
        shared_map(&[(AWS_REGION_NAME, "ap-south-1")]),
    );
    let environment = read_environment(&secrets, &EVERY_READ)
        .await
        .expect("every name reads");
    assert_eq!(reads_of(&reader), [AWS_BEARER_TOKEN_BEDROCK]);
    assert_eq!(
        environment
            .bearer_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("vault-bearer")
    );
    assert_eq!(environment.region_name.as_deref(), Some("ap-south-1"));
}

// the chat route answers this text with a 500 and the guardrail scan fails with it, so it carries the name and no answered value
#[test]
fn live_reads_error_names_only_the_variable() {
    let error = AwsReadError {
        name: AWS_BEARER_TOKEN_BEDROCK,
        source: SecretLookupError::CircleCiTokenMissing,
    };
    assert_eq!(
        error.to_string(),
        "the secret AWS_BEARER_TOKEN_BEDROCK could not be read"
    );
}
