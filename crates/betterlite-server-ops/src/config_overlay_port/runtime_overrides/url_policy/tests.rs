#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::user_url_policy::Settings;
use betterlite_http::user_url::validate::UserUrlPolicySource as _;
use serde_json::json;

use super::{LiveUserUrlPolicy, RuntimeOverrides};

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
