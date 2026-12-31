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

#[rstest]
fn unused_secrets_stay_out_of_kwargs(
    #[values(Action::List, Action::Retrieve, Action::Delete)] action: Action,
) {
    let registry = CredentialRegistry::default();
    let item = r#"{"credential_name":"live","credential_info":{},"credential_values":{
        "aws_session_token":"aws-unused","azure_ad_token":"azure-unused","api_key":"sk-live",
        "extra_headers":{"X-API-Key":"sk-header"},"extra_body":{"nested":{"token":"sk-body"}},
        "after":"vs_a","limit":5,"ssl_verify":false,"timeout":7,"request_timeout":0.001}}"#;
    registry.upsert_credentials(vec![serde_json::from_str(item).unwrap()]);
    let mut args: Arguments = serde_json::from_str(INPUT).unwrap();
    args.fill_credentials(&registry, action).unwrap();
    let headers = args.extra_headers.unwrap();
    assert!(headers.contains_key("X-API-Key"));
    assert!(!format!("{headers:?}").contains("sk-header"));
    assert!(args.extra_body.is_none());
    assert!(args.request_timeout.is_none());
    assert_eq!(args.timeout, Some(7.0_f64));
    assert!(args.api_key.is_some());
    assert_eq!(args.ssl_verify, Some(false));
    let list = matches!(action, Action::List);
    assert_eq!(args.after.as_deref(), list.then_some("vs_a"));
    assert_eq!(args.limit, list.then_some(5_i64));
    assert!(args.kwargs.keys().map(String::as_str).eq(["model"]));
}
