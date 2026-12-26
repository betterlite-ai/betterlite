#![cfg(test)]

use super::Chain;
use crate::routes::tests::{empty_config, state_for};
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials as _;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;

#[tokio::test]
async fn bedrock_credentials() {
    let state = state_for(&empty_config());
    let environment = BTreeMap::from([
        ("AWS_ACCESS_KEY_ID".to_owned(), "test-id".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "test-secret".to_owned()),
    ]);
    let settings = AwsSettings::default().with_environment(&environment);
    let credentials = Chain(&state.shared.aws_credentials)
        .resolve(&settings, "us-east-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "test-id");
    assert_eq!(credentials.secret_access_key.expose_secret(), "test-secret");
}
