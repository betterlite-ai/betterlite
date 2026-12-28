#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::user_url_policy::Settings;
use betterlite_http::user_url::validate::UserUrlPolicySource as _;
use serde_json::json;

use super::{LiveProviderHosts, LiveUserUrlPolicy, RuntimeOverrides, callbacks};
use betterlite_config::sections::provider_url_destination::Settings as Destinations;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;

#[test]
fn live_policy_pass_through_refreshes_provider_hosts_for_each_request() {
    assert!(callbacks(None).settings.allowed_hosts.is_empty());
    let startup = AllowedDestination::parse("old.test").unwrap();
    let hosts = LiveProviderHosts {
        overrides: Arc::new(RuntimeOverrides::default()),
        startup: Destinations {
            allowed_hosts: vec![startup.clone()],
        },
    };
    assert_eq!(callbacks(Some(&hosts)).settings.allowed_hosts, [startup]);
    hosts
        .overrides
        .set_provider_url_allowed_hosts(json!(["https://NEW.test"]))
        .unwrap();
    assert_eq!(
        callbacks(Some(&hosts)).settings.allowed_hosts,
        [AllowedDestination::parse("https://new.test:443").unwrap()]
    );
    hosts
        .overrides
        .set_provider_url_allowed_hosts(json!([]))
        .unwrap();
    assert!(callbacks(Some(&hosts)).settings.allowed_hosts.is_empty());
}

#[test]
fn live_policy_validation_keeps_the_configured_hosts() {
    let policy = LiveUserUrlPolicy {
        overrides: Arc::new(RuntimeOverrides::default()),
        startup: Settings {
            user_url_allowed_hosts: vec!["local.test".to_owned()],
            user_url_validation: true,
        },
    };
    assert!(policy.validation());
    policy.overrides.set_user_url_validation(false);
    assert!(!policy.validation());
    assert_eq!(policy.allowed_hosts(), ["local.test"]);
    policy
        .overrides
        .set_user_url_allowed_hosts(json!([]))
        .unwrap();
    assert!(policy.allowed_hosts().is_empty());
    assert!(!policy.validation());
}

#[test]
fn live_policy_hosts_keep_the_configured_switch() {
    let policy = LiveUserUrlPolicy {
        overrides: Arc::new(RuntimeOverrides::default()),
        startup: Settings {
            user_url_allowed_hosts: vec!["old.test".to_owned()],
            user_url_validation: false,
        },
    };
    assert_eq!(policy.allowed_hosts(), ["old.test"]);
    policy
        .overrides
        .set_user_url_allowed_hosts(json!(["new.test"]))
        .unwrap();
    assert_eq!(policy.allowed_hosts(), ["new.test"]);
    assert!(!policy.validation());
    policy.overrides.set_user_url_validation(true);
    assert!(policy.validation());
    assert_eq!(policy.allowed_hosts(), ["new.test"]);
}
