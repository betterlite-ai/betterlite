#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::oauth_client::document::{OAuthUserInfo, decode_oauth_provider_document};
use betterlite_auth::sso_types::roles::{highest_privilege_role, role_from_name};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::microsoft_login::load_microsoft_settings;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::NamedTempFile;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

use super::profile::openid_from_response;
use super::roles::app_roles_from_id_token;

mod callback;

fn token(payload: &str) -> SecretString {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    SecretString::from(format!("{header}.{}.", URL_SAFE_NO_PAD.encode(payload)))
}

#[rstest]
#[case::app_precedence(r#"{"app_roles":["proxy_admin"],"roles":["internal_user"]}"#, &["proxy_admin"])]
#[case::empty_list_fallback(r#"{"app_roles":[],"roles":["internal_user"]}"#, &["internal_user"])]
#[case::null_fallback(r#"{"app_roles":null,"roles":["internal_user"]}"#, &["internal_user"])]
#[case::absent_fallback(r#"{"roles":["internal_user"]}"#, &["internal_user"])]
#[case::empty_string(r#"{"app_roles":"","roles":["internal_user"]}"#, &["internal_user"])]
#[case::false_value(r#"{"app_roles":false,"roles":["internal_user"]}"#, &["internal_user"])]
#[case::zero(r#"{"app_roles":0,"roles":["internal_user"]}"#, &["internal_user"])]
#[case::empty_object(r#"{"app_roles":{},"roles":["internal_user"]}"#, &["internal_user"])]
#[case::scalar_masks(r#"{"app_roles":"proxy_admin","roles":["internal_user"]}"#, &[])]
#[case::object_masks(r#"{"app_roles":{"role":"proxy_admin"},"roles":["internal_user"]}"#, &[])]
#[case::true_masks(r#"{"app_roles":true,"roles":["internal_user"]}"#, &[])]
#[case::number_masks(r#"{"app_roles":1,"roles":["internal_user"]}"#, &[])]
#[case::bad_roles(r#"{"roles":"proxy_admin"}"#, &[])]
#[case::heterogeneous(r#"{"app_roles":[null,4,true,{},["proxy_admin"],"internal_user"]}"#, &["internal_user"])]
#[case::empty(r#"{}"#, &[])]
fn selects_roles(#[case] payload: &str, #[case] expected: &[&str]) {
    assert_eq!(app_roles_from_id_token(Some(&token(payload))), expected);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::opaque(Some("opaque"))]
#[case::bad_payload(Some("e30.@@@."))]
fn unusable_tokens_have_no_roles(#[case] text: Option<&str>) {
    let secret = text.map(SecretString::from);
    assert!(app_roles_from_id_token(secret.as_ref()).is_empty());
}

#[test]
fn profile_fields_and_role_are_projected() {
    let response: OAuthUserInfo = decode_oauth_provider_document(br#"{"userPrincipalName":"USER@EXAMPLE.COM","mail":"other@example.com","id":"oid","displayName":"Name","givenName":"First","surname":"Last"}"#).unwrap();
    let settings = load_microsoft_settings(&BTreeMap::new());
    let roles =
        app_roles_from_id_token(Some(&token(r#"{"roles":["internal_user","PROXY_ADMIN"]}"#)));
    let role = highest_privilege_role(roles.iter().filter_map(|name| role_from_name(name)));
    let identity = openid_from_response(
        &response,
        &settings,
        vec!["g".to_owned(), "g".to_owned()],
        role,
    )
    .unwrap();
    assert_eq!(identity.email.as_deref(), Some("user@example.com"));
    assert_eq!(identity.id.as_deref(), Some("oid"));
    assert_eq!(identity.display_name.as_deref(), Some("Name"));
    assert_eq!(identity.first_name.as_deref(), Some("First"));
    assert_eq!(identity.last_name.as_deref(), Some("Last"));
    assert_eq!(identity.provider.as_deref(), Some("microsoft"));
    assert_eq!(identity.team_ids, ["g", "g"]);
    assert_eq!(identity.user_role, Some(UserRole::ProxyAdmin));
    assert!(identity.extra_fields.is_none());
    assert!(identity.picture.is_none());
}

#[rstest]
#[case::empty(
    r#"{"custom":"","mail":"FALLBACK@EXAMPLE.COM"}"#,
    Some("fallback@example.com"),
    Some("")
)]
#[case::null(
    r#"{"custom":null,"mail":"FALLBACK@EXAMPLE.COM"}"#,
    Some("fallback@example.com"),
    None
)]
#[case::absent(
    r#"{"mail":"FALLBACK@EXAMPLE.COM"}"#,
    Some("fallback@example.com"),
    None
)]
#[case::no_mail(r#"{}"#, None, None)]
#[case::empty_mail(r#"{"mail":""}"#, Some(""), None)]
#[case::null_mail(r#"{"mail":null}"#, None, None)]
#[case::custom(r#"{"custom":"VALUE","mail":"ignored"}"#, Some("value"), Some("VALUE"))]
fn custom_fields_and_mail_fallback(
    #[case] document: &str,
    #[case] email: Option<&str>,
    #[case] profile: Option<&str>,
) {
    let env = ["EMAIL", "DISPLAY_NAME", "ID", "FIRST_NAME", "LAST_NAME"].map(|name| {
        (
            format!("MICROSOFT_USER_{name}_ATTRIBUTE"),
            "custom".to_owned(),
        )
    });
    let settings = load_microsoft_settings(&BTreeMap::from(env));
    let response: OAuthUserInfo = decode_oauth_provider_document(document.as_bytes()).unwrap();
    let identity = openid_from_response(&response, &settings, Vec::new(), None).unwrap();
    assert_eq!(identity.email.as_deref(), email);
    assert_eq!(identity.id.as_deref(), profile);
    assert_eq!(identity.display_name.as_deref(), profile);
    assert_eq!(identity.first_name.as_deref(), profile);
    assert_eq!(identity.last_name.as_deref(), profile);
    assert!(identity.team_ids.is_empty());
    assert!(identity.user_role.is_none());
}

#[rstest]
#[case::email("userPrincipalName")]
#[case::mail("mail")]
#[case::id("id")]
#[case::display_name("displayName")]
#[case::first_name("givenName")]
#[case::last_name("surname")]
fn wrong_profile_types_name_the_field(#[case] field: &str) {
    let response =
        decode_oauth_provider_document(format!(r#"{{"{field}":42}}"#).as_bytes()).unwrap();
    let settings = load_microsoft_settings(&BTreeMap::new());
    let error = openid_from_response(&response, &settings, Vec::new(), None).unwrap_err();
    assert!(error.to_string().contains(field));
}

#[rstest]
#[case::absent(None, "DEBUG")]
#[case::empty(Some(""), "DEBUG")]
#[case::malformed(Some("private-malformed-token"), "ERROR")]
fn token_failures_log_without_secrets(#[case] text: Option<&str>, #[case] level: &str) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .with_max_level(Level::DEBUG)
        .with_ansi(false)
        .without_time()
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let _guard = set_default(subscriber);
    let secret = text.map(SecretString::from);
    assert!(app_roles_from_id_token(secret.as_ref()).is_empty());
    let written = fs::read_to_string(log.path()).unwrap();
    assert!(written.contains(level));
    assert!(!written.contains("private-malformed-token"));
}
