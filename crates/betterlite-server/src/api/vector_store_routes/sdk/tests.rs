#![cfg(test)]

use rstest::rstest;
use tracing::Level;

use super::{Action, Arguments};
use crate::credentials::registry::CredentialRegistry;
use crate::health_readiness::tests::support::capture_logs;

const INPUT: &str = r#"{"litellm_credential_name":"live","model":"group"}"#;

#[rstest]
#[case::removed(true)]
#[case::empty(false)]
fn missing_credential_warns(#[case] removed: bool) {
    let registry = CredentialRegistry::default();
    let item = r#"{"credential_name":"live","credential_info":{},"credential_values":{}}"#;
    registry.upsert_credentials(vec![serde_json::from_str(item).unwrap()]);
    if removed {
        registry.remove_credential("live");
    }
    let (logs, _guard) = capture_logs(Level::WARN);
    let mut args: Arguments = serde_json::from_str(INPUT).unwrap();
    args.fill_credentials(&registry, Action::List).unwrap();
    assert!(args.api_key.is_none());
    assert_eq!(
        logs.contents()
            .contains("WARN litellm_credential_name=live"),
        removed
    );
}

#[test]
fn unused_secrets_stay_out_of_kwargs() {
    let registry = CredentialRegistry::default();
    let item = r#"{"credential_name":"live","credential_info":{},"credential_values":{
        "aws_session_token":"aws-unused","azure_ad_token":"azure-unused","api_key":"sk-live",
        "after":"vs_a","limit":5,"ssl_verify":false}}"#;
    registry.upsert_credentials(vec![serde_json::from_str(item).unwrap()]);
    let mut args: Arguments = serde_json::from_str(INPUT).unwrap();
    args.fill_credentials(&registry, Action::List).unwrap();
    assert!(args.api_key.is_some());
    assert_eq!(args.ssl_verify, Some(false));
    assert_eq!(args.after.as_deref(), Some("vs_a"));
    assert_eq!(args.limit, Some(5));
    assert!(args.kwargs.keys().map(String::as_str).eq(["model"]));
}
