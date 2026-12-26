#![cfg(test)]

use super::{Chain, Provider};
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::state::ServerState;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials as _;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::Arc;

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

#[rstest]
#[case::literal("true", true)]
#[case::mixed_case("True", true)]
#[case::padded(" true ", false)]
#[case::padded_alias(" yes", false)]
#[case::numeric("1", false)]
#[case::yes("yes", false)]
#[case::on("on", false)]
#[case::empty("", false)]
#[case::invalid("junk", false)]
#[tokio::test]
async fn secret_redaction_switch(#[case] raw: &str, #[case] disabled: bool) {
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config);
    shared
        .environment
        .insert("LITELLM_DISABLE_REDACT_SECRETS".to_owned(), raw.to_owned());
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let provider = Provider::build(&server).unwrap();
    assert_eq!(provider.disable_redaction, disabled);
}
