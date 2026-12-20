#![cfg(test)]

use super::{Snapshot, boot_environment};
use crate::loader::ConfigLoader;
use crate::sections::settings::{Section, SettingsStore};
use crate::sso_browser_session::Access;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;

const PROVIDERS: &str = include_str!("../../fuzz/corpus/config_yaml/sso-services-providers");

#[test]
fn loads_sso_service_snapshot() {
    let lookup = BTreeMap::from([
        ("MASTER".to_owned(), "test-master".to_owned()),
        ("OIDC_SECRET".to_owned(), "client-value".to_owned()),
        ("MICROSOFT_TENANT".to_owned(), "boot".to_owned()),
        ("GOOGLE_CLIENT_ID".to_owned(), "google".to_owned()),
    ]);
    let loaded = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(PROVIDERS)
    .unwrap();
    let mut env = boot_environment(&loaded, lookup);
    assert_eq!(env["MICROSOFT_TENANT"], "original");
    env.insert("MICROSOFT_TENANT".to_owned(), "published".to_owned());
    env.insert("PROXY_BASE_URL".to_owned(), "https://new.test".to_owned());
    let general = SettingsStore::from(Section::GeneralSettings);
    let view = Snapshot::load(&loaded, &general, &env).unwrap();
    check_login(&view);
    assert_eq!(view.policy.access, Access::Group(Some("staff".to_owned())));
    let sections = &view.config.sections;
    assert!(sections.sso_status_debug.default_team_disabled);
    assert!(view.sync.proxy_admin_id.is_none());
    assert_eq!(
        sections.auth_context_sources.generic_client_id.as_deref(),
        Some("configured")
    );
    assert_eq!(sections.trusted_network.proxy_base_url, "https://new.test");
    assert_eq!(
        sections.sso_status_debug.proxy_base_url.as_deref(),
        Some("https://new.test")
    );

    assert_eq!(
        loaded.sections.microsoft_sso.tenant.as_deref(),
        Some("boot")
    );
}

#[test]
fn replays_the_config_yaml_corpus() {
    let lookup = BTreeMap::from([
        ("MASTER".to_owned(), "master".to_owned()),
        ("OIDC_SECRET".to_owned(), "secret".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(PROVIDERS)
    .unwrap();
    let general = SettingsStore::from(Section::GeneralSettings);
    let mut env = boot_environment(&config, lookup);
    env.insert("PROXY_DEFAULT_TEAM_DISABLED".to_owned(), "true".to_owned());
    env.insert("PROXY_ADMIN_ID".to_owned(), "admin".to_owned());
    let snapshot = Snapshot::load(&config, &general, &env).unwrap();
    assert!(
        snapshot
            .config
            .sections
            .sso_status_debug
            .default_team_disabled
    );
    assert_eq!(snapshot.sync.proxy_admin_id.as_deref(), Some("admin"));
    env.insert("PROXY_ADMIN_ID".to_owned(), String::new());
    let empty = Snapshot::load(&config, &general, &env).unwrap();
    assert!(empty.sync.proxy_admin_id.is_none());
}

fn check_login(view: &Snapshot) {
    let login = &view.login;
    assert_eq!(login.microsoft.tenant.as_deref(), Some("published"));
    assert_eq!(login.providers.google_client_id.as_deref(), Some("google"));
    assert_eq!(
        login.providers.generic_client_id.as_deref(),
        Some("configured")
    );
    assert_eq!(
        login
            .mappings
            .client_secret
            .as_ref()
            .unwrap()
            .expose_secret(),
        "client-value"
    );
    assert_eq!(login.saml.sp_entity_id.as_deref(), Some("dashboard"));
    assert!(login.pkce.use_pkce);
    assert!(login.login_form.hide_default_credentials_hint);
    assert_eq!(
        login.login_return.control_plane_url.as_deref(),
        Some("https://control.example/")
    );
    assert_eq!(login.login_form.proxy_base_url, "https://new.test");
}
