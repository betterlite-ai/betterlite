#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource as _;
use pyo3_async_runtimes::tokio::get_runtime;
use secrecy::ExposeSecret as _;

use super::GenaiCore;

// no HOME, no metadata endpoint and the keys only in the session map, so the answer can only come from the session's chain
const SESSION: &str = r#"{"environment": {"AWS_ACCESS_KEY_ID": "AKIDSESSION", "AWS_SECRET_ACCESS_KEY": "session-secret", "AWS_EC2_METADATA_DISABLED": "true"}}"#;

#[test]
fn config_resolves_aws_through_the_session_chain() {
    let core = GenaiCore::build(SESSION).unwrap();
    let settings = AwsSettings::default();
    let credentials = get_runtime()
        .block_on(core.session.aws.credentials(&settings))
        .unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "AKIDSESSION");
    assert_eq!(
        credentials.secret_access_key.expose_secret(),
        "session-secret"
    );
}

// litellm.google_genai builds a session per call, so two calls start with two chains and two IAM caches
#[test]
fn each_session_builds_its_own_chain() {
    let first = GenaiCore::build(SESSION).unwrap();
    let second = GenaiCore::build(SESSION).unwrap();
    assert!(!Arc::ptr_eq(&first.session.aws, &second.session.aws));
}
