#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::ConfigLoader;

#[test]
fn redirect_settings_preserve_mixed_auth_sources() {
    let lookup = BTreeMap::from([
        (
            "AUTO_REDIRECT_UI_LOGIN_TO_SSO".to_owned(),
            "true".to_owned(),
        ),
        ("MICROSOFT_CLIENT_ID".to_owned(), String::new()),
        ("GOOGLE_CLIENT_ID".to_owned(), "google".to_owned()),
        ("SAML_IDP_METADATA_XML".to_owned(), String::new()),
        (
            "SAML_IDP_METADATA_URL".to_owned(),
            "https://idp.example".to_owned(),
        ),
    ]);
    let sections = ConfigLoader { lookup }.load("{}").unwrap().sections;
    assert!(sections.ui_discovery.auto_redirect_ui_login_to_sso.0);
    let auth = sections.auth_context_sources;
    assert_eq!(auth.microsoft_client_id.as_deref(), Some(""));
    assert_eq!(auth.google_client_id.as_deref(), Some("google"));
    assert_eq!(auth.generic_client_id, None);
    assert_eq!(auth.saml_idp_metadata_xml.as_deref(), Some(""));
    assert_eq!(
        auth.saml_idp_metadata_url.as_deref(),
        Some("https://idp.example")
    );
}
