use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::cooldown_decisions::{
    AllowedFailsPolicy as SectionPolicy, Settings,
};
use betterlite_config::sections::cooldown_state as state_section;
use rust_decimal::Decimal;

use crate::cooldown_decisions::config::{
    CooldownDecisionError, cooldown_policy, cooldown_settings,
};
use crate::cooldown_decisions::failure::Seconds;
use crate::cooldown_decisions::policy::{AllowedFailsPolicy, CooldownPolicy, FailureThresholds};
use crate::cooldown_state::settings::Settings as CacheSettings;

const fn mapped_policy() -> SectionPolicy {
    SectionPolicy {
        content_policy_violation: Some(1),
        bad_request: Some(2),
        authentication: Some(3),
        timeout: Some(4),
        rate_limit: Some(5),
        internal_server: Some(6),
        service_unavailable: Some(7),
        bad_gateway: Some(8),
        not_found: Some(9),
    }
}

#[test]
fn cooldown_policy_maps_every_section_field() {
    let section = Settings {
        allowed_fails: 2,
        default_allowed_fails: 4,
        cooldown_time: 12.5,
        disable_cooldowns: true,
        allowed_fails_policy: Some(mapped_policy()),
        deployments: Vec::new(),
        failure_ratio_threshold: 0.25,
        minimum_requests: 9,
        single_deployment_traffic: 40,
    };
    let policy = cooldown_policy(&section).unwrap();
    assert_eq!(
        policy,
        CooldownPolicy {
            allowed_fails: 2,
            default_allowed_fails: 4,
            cooldown_time: Seconds(12.5),
            disable_cooldowns: true,
            allowed_fails_policy: Some(AllowedFailsPolicy {
                content_policy_violation_error: Some(1),
                bad_request_error: Some(2),
                authentication_error: Some(3),
                timeout_error: Some(4),
                rate_limit_error: Some(5),
                internal_server_error: Some(6),
                service_unavailable_error: Some(7),
                bad_gateway_error: Some(8),
                not_found_error: Some(9),
            }),
            thresholds: FailureThresholds {
                ratio: Decimal::new(25, 2),
                minimum_requests: 9,
                single_deployment_traffic: 40,
            },
        }
    );
}

#[test]
fn cooldown_policy_maps_the_loaded_defaults() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("router_settings: {}\nmodel_list: []\n")
    .unwrap();
    let policy = cooldown_policy(&config.sections.cooldown_decisions).unwrap();
    assert_eq!(
        policy,
        CooldownPolicy {
            allowed_fails: 3,
            default_allowed_fails: 3,
            cooldown_time: Seconds(5.0),
            disable_cooldowns: false,
            allowed_fails_policy: None,
            thresholds: FailureThresholds {
                ratio: Decimal::new(5, 1),
                minimum_requests: 5,
                single_deployment_traffic: 1000,
            },
        }
    );
}

#[test]
fn cooldown_policy_rejects_a_non_finite_failure_ratio() {
    let section = Settings {
        allowed_fails: 0,
        default_allowed_fails: 0,
        cooldown_time: 0.0,
        disable_cooldowns: false,
        allowed_fails_policy: None,
        deployments: Vec::new(),
        failure_ratio_threshold: f64::NAN,
        minimum_requests: 0,
        single_deployment_traffic: 0,
    };
    assert!(matches!(
        cooldown_policy(&section),
        Err(CooldownDecisionError::FailureRatio { value, .. }) if value.is_nan()
    ));
}

#[test]
fn the_router_settings_carry_every_configured_key() {
    let section = Box::new(state_section::CooldownStateSettings {
        enable_health_check_routing: true,
        staleness_threshold: 90.0,
        ignore_transient_errors: true,
        read_interval_seconds: 0.25,
        read_batch_capacity: 2,
    });
    assert_eq!(
        cooldown_settings(&section, 12.0),
        CacheSettings {
            default_cooldown_time: 12.0,
            redis_read_interval_seconds: 0.25,
            enable_health_check_routing: true,
            staleness_threshold: 90.0,
            ignore_transient_errors: true,
            read_batch_capacity: 2,
        }
    );
}

#[test]
fn an_empty_section_keeps_the_router_defaults() {
    let section = state_section::Settings::default();
    assert_eq!(cooldown_settings(&section, 5.0), CacheSettings::default());
}
