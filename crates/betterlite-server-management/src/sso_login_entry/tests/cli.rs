#![cfg(test)]

use super::{build, cookies, generic_settings, header_value, microsoft_settings};
use crate::cli_login_flow::cache::Local;
use crate::cli_login_flow::{Login, decode_cli_flow};
use crate::sso_login_entry::routes;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::sso_login_entry::LoginEntrySettings;
use chrono::DateTime;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt as _;

#[rstest]
#[case::generic(generic_settings(), true, "%3AABCD-2345")]
#[case::microsoft(microsoft_settings(Some("secret")), false, "")]
#[tokio::test]
async fn cli_state_reaches_provider(
    #[case] settings: LoginEntrySettings,
    #[case] enabled: bool,
    #[case] suffix: &str,
) {
    let built = build(settings);
    let mut general = SettingsStore::from(Section::GeneralSettings);
    general.load_yaml(BTreeMap::from([(
        "allow_cli_sso_verification_uri_complete".to_owned(),
        JsonValue::Bool(enabled),
    )]));
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap();
    let local = Local::from_clock(Arc::new(|| DateTime::UNIX_EPOCH)).unwrap();
    let cli = Login::load(&built.state, &config, &general, Some(&local)).unwrap();
    let flow = decode_cli_flow(br#"{"poll_secret_hash":"x"}"#).unwrap();
    cli.stores.save("cli-123456789012", &flow).await.unwrap();
    let uri = concat!(
        "/sso/key/generate?source=litellm-cli&key=cli-123456789012",
        "&user_code=ABCD-2345&existing_key=ignored"
    );
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = routes(built.state, cli).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = header_value(&response, header::LOCATION).unwrap();
    assert!(location.ends_with(&format!(
        "state=litellm-session-token%3Acli-123456789012{suffix}"
    )));
    assert!(!location.contains("ignored"));
    assert!(
        cookies(&response)
            .first()
            .unwrap()
            .contains("litellm-session-token:cli-123456789012")
    );
}
