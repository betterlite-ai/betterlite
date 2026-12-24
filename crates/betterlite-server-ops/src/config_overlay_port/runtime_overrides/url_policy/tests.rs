#![cfg(test)]

use std::sync::{Arc, RwLock};

use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::user_url_policy::Settings as UserUrlPolicy;
use betterlite_core::api::request_setup_options::{RequestSetupOptions, RequestSetupSettings};
use betterlite_http::user_url::validate::UserUrlPolicySource as _;

use super::{LiveProviderHosts, LiveUserUrlPolicy};
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;

fn live(overrides: &Arc<RuntimeOverrides>) -> LiveUserUrlPolicy {
    LiveUserUrlPolicy {
        overrides: Arc::clone(overrides),
        startup: UserUrlPolicy {
            user_url_validation: true,
            user_url_allowed_hosts: vec!["config.test".to_owned()],
        },
    }
}

fn hosts(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[test]
fn live_policy_without_a_stored_row_is_the_config_policy() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let current = live(&overrides).current();
    assert!(current.user_url_validation);
    assert_eq!(current.user_url_allowed_hosts, ["config.test"]);
}

#[test]
fn live_policy_stored_hosts_keep_the_config_validation_flag() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides
        .set_user_url_allowed_hosts(hosts(r#"["stored.test"]"#))
        .unwrap();
    let current = live(&overrides).current();
    assert!(current.user_url_validation);
    assert_eq!(current.user_url_allowed_hosts, ["stored.test"]);
}

#[test]
fn live_policy_stored_validation_keeps_the_config_host_list() {
    let overrides = Arc::new(RuntimeOverrides::default());
    overrides.set_user_url_validation(false);
    let current = live(&overrides).current();
    assert!(!current.user_url_validation);
    assert_eq!(current.user_url_allowed_hosts, ["config.test"]);
}

#[test]
fn live_policy_reads_a_row_stored_after_it_was_built() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let policy = live(&overrides);
    assert!(policy.current().user_url_validation);
    overrides.set_user_url_validation(false);
    overrides.set_user_url_allowed_hosts(hosts("null")).unwrap();
    let current = policy.current();
    assert!(!current.user_url_validation);
    assert!(current.user_url_allowed_hosts.is_empty());
}

#[test]
fn live_policy_provider_hosts_replace_the_setup_copy() {
    let overrides = Arc::new(RuntimeOverrides::default());
    let config_hosts: Vec<AllowedDestination> = AllowedDestination::parse("config.test")
        .into_iter()
        .collect();
    let live = LiveProviderHosts {
        overrides: Arc::clone(&overrides),
        startup: config_hosts.clone(),
    };
    let setup = RwLock::new(RequestSetupOptions {
        settings: RequestSetupSettings {
            callback_disabling: false,
            missing_session_id: None,
            otel_v2_enabled: true,
            default_team_settings: Vec::new(),
            allowed_hosts: Vec::new(),
        },
        session_ids: (),
        decryption: (),
        environment: (),
    });
    assert_eq!(live.refresh(&setup).settings.allowed_hosts, config_hosts);
    overrides
        .set_provider_url_allowed_hosts(hosts(r#"["stored.test"]"#))
        .unwrap();
    let stored: Vec<AllowedDestination> = AllowedDestination::parse("stored.test")
        .into_iter()
        .collect();
    assert_eq!(live.refresh(&setup).settings.allowed_hosts, stored);
}
