#![cfg(test)]

use super::{
    build, cookies, discovery_fixture, generic_settings, google_settings, header_value,
    microsoft_settings,
};
use crate::cli_login_flow::cache::Local;
use crate::cli_login_flow::{Login, decode_cli_flow};
use crate::sso_login_entry::routes;
use crate::sso_login_entry::state::{GoogleLogin, SsoLoginEntryState};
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

async fn pending_login(state: &SsoLoginEntryState, enabled: bool) -> Login {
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
    let cli = Login::load(state, &config, &general, Some(&local)).unwrap();
    let flow = decode_cli_flow(br#"{"poll_secret_hash":"x"}"#).unwrap();
    cli.stores.save("cli-123456789012", &flow).await.unwrap();
    cli
}

#[rstest]
#[case::generic(generic_settings(), true, "%3AABCD-2345")]
#[case::microsoft(microsoft_settings(Some("secret")), false, "")]
#[case::google(google_settings(Some("secret")), true, "%3AABCD-2345")]
#[tokio::test]
async fn cli_state_reaches_provider(
    #[case] settings: LoginEntrySettings,
    #[case] enabled: bool,
    #[case] suffix: &str,
) {
    let discovery = settings
        .providers
        .google_client_id
        .is_some()
        .then(discovery_fixture);
    let mut built = build(settings);
    if let Some(fixture) = &discovery {
        built.state.google = GoogleLogin {
            discovery_url: Some(format!("http://{}/discovery", fixture.address)),
            allow_insecure_http: true,
        };
    }
    let cli = pending_login(&built.state, enabled).await;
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
    if let Some(server) = discovery {
        assert_eq!(server.finish().unwrap().line, "GET /discovery HTTP/1.1");
    }
}
