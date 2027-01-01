#![cfg(test)]

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use secrecy::{ExposeSecret, SecretString};

use super::super::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_REGION, AWS_REGION_NAME, AwsEnvironment, AwsRead, AwsReadError,
    BEDROCK_MANTLE_API_BASE, BEDROCK_MANTLE_API_KEY, BEDROCK_MANTLE_REGION, read_environment,
};
use super::{answering, reads_of, shared_map};
use crate::mantle_inputs::records::MantleGlobals;

#[tokio::test]
async fn mantle_region_reads_down_the_chain_to_aws_region() {
    let reader = answering(&[(AWS_REGION, "ap-south-1")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &[AwsRead::MantleRegion])
        .await
        .expect("the region chain reads");
    assert_eq!(
        reads_of(&reader),
        [BEDROCK_MANTLE_REGION, AWS_REGION_NAME, AWS_REGION]
    );
    assert_eq!(environment.region.as_deref(), Some("ap-south-1"));
    assert!(environment.mantle_region.is_none());
    assert!(environment.region_name.is_none());
}

#[tokio::test]
async fn mantle_region_stops_at_an_answered_mantle_region() {
    let reader = answering(&[
        (BEDROCK_MANTLE_REGION, "eu-west-1"),
        (AWS_REGION_NAME, "us-west-2"),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &[AwsRead::MantleRegion])
        .await
        .expect("the region chain reads");
    assert_eq!(reads_of(&reader), [BEDROCK_MANTLE_REGION]);
    assert_eq!(environment.mantle_region.as_deref(), Some("eu-west-1"));
    assert!(environment.region_name.is_none());
}

#[tokio::test]
async fn mantle_region_moves_past_an_empty_mantle_region() {
    let reader = answering(&[]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![BEDROCK_MANTLE_API_KEY.to_owned()]),
        shared_map(&[(BEDROCK_MANTLE_REGION, ""), (AWS_REGION_NAME, "eu-north-1")]),
    );
    let environment = read_environment(&secrets, &[AwsRead::MantleRegion])
        .await
        .expect("the region chain reads");
    assert!(reads_of(&reader).is_empty());
    assert!(environment.mantle_region.is_none());
    assert_eq!(environment.region_name.as_deref(), Some("eu-north-1"));
}

#[tokio::test]
async fn mantle_bearer_with_a_mantle_key_reads_no_aws_bearer() {
    let reader = answering(&[
        (BEDROCK_MANTLE_API_KEY, "mantle-key"),
        (AWS_BEARER_TOKEN_BEDROCK, "aws-bearer"),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &[AwsRead::MantleBearer])
        .await
        .expect("the bearer chain reads");
    assert_eq!(reads_of(&reader), [BEDROCK_MANTLE_API_KEY]);
    assert_eq!(
        environment
            .mantle_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("mantle-key")
    );
    assert!(environment.bearer_token.is_none());
}

#[tokio::test]
async fn mantle_bearer_without_a_mantle_key_fills_the_aws_bearer() {
    let reader = answering(&[(AWS_BEARER_TOKEN_BEDROCK, "aws-bearer")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &[AwsRead::MantleBearer])
        .await
        .expect("the bearer chain reads");
    assert_eq!(
        reads_of(&reader),
        [BEDROCK_MANTLE_API_KEY, AWS_BEARER_TOKEN_BEDROCK]
    );
    assert!(environment.mantle_api_key.is_none());
    assert_eq!(
        environment
            .bearer_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("aws-bearer")
    );
}

#[tokio::test]
async fn mantle_a_boolean_mantle_key_reads_as_unset() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: shared_map(&[
            (BEDROCK_MANTLE_API_KEY, "true"),
            (AWS_BEARER_TOKEN_BEDROCK, "aws-bearer"),
        ]),
    };
    let environment = read_environment(&secrets, &[AwsRead::MantleBearer])
        .await
        .expect("the bearer chain reads");
    assert!(environment.mantle_api_key.is_none());
    assert_eq!(
        environment
            .bearer_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("aws-bearer")
    );
}

#[tokio::test]
async fn mantle_api_base_reads_its_own_name() {
    let reader = answering(&[(BEDROCK_MANTLE_API_BASE, "https://mantle.example/v1")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, shared_map(&[]));
    let environment = read_environment(&secrets, &[AwsRead::MantleApiBase])
        .await
        .expect("the base reads");
    assert_eq!(reads_of(&reader), [BEDROCK_MANTLE_API_BASE]);
    assert_eq!(
        environment.mantle_api_base.as_deref(),
        Some("https://mantle.example/v1")
    );
}

#[test]
fn mantle_globals_take_all_six_answers() {
    let environment = AwsEnvironment {
        region_name: Some("us-east-2".to_owned()),
        region: Some("us-west-1".to_owned()),
        runtime_endpoint: Some("https://runtime.example".to_owned()),
        bearer_token: Some(SecretString::from("aws-bearer")),
        mantle_region: Some("eu-west-1".to_owned()),
        mantle_api_base: Some("https://mantle.example/v1".to_owned()),
        mantle_api_key: Some(SecretString::from("mantle-key")),
        attempt_keys: None,
    };
    let globals = MantleGlobals::from(&environment);
    assert_eq!(
        globals
            .mantle_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("mantle-key")
    );
    assert_eq!(
        globals.mantle_api_base.as_deref(),
        Some("https://mantle.example/v1")
    );
    assert_eq!(globals.mantle_region.as_deref(), Some("eu-west-1"));
    assert_eq!(
        globals
            .aws_bearer_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("aws-bearer")
    );
    assert_eq!(globals.aws_region_name.as_deref(), Some("us-east-2"));
    assert_eq!(globals.aws_region.as_deref(), Some("us-west-1"));
}

#[test]
fn mantle_a_lookup_error_names_the_variable() {
    let error = AwsReadError {
        name: BEDROCK_MANTLE_API_KEY,
        source: SecretLookupError::CircleCiTokenMissing,
    };
    assert_eq!(
        error.to_string(),
        "the secret BEDROCK_MANTLE_API_KEY could not be read"
    );
}
