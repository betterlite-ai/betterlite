use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::enkryptai_detection::DEFAULT_API_BASE;
use rstest::rstest;
use secrecy::ExposeSecret as _;

#[test]
fn prompt_enkryptai_config_loads_defaults_and_the_environment_key() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert_eq!(configured.api_key.expose_secret(), "env-key");
    assert_eq!(configured.api_base, DEFAULT_API_BASE);
    assert_eq!(configured.policy_name, None);
    assert!(configured.block_on_violation);
    assert_eq!(configured.guardrail_name, "guard");
}

#[test]
fn prompt_enkryptai_config_reads_the_api_base_environment() {
    let lookup = BTreeMap::from([
        ("ENKRYPTAI_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "ENKRYPTAI_API_BASE".to_owned(),
            "http://enkrypt.test".to_owned(),
        ),
    ]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert_eq!(configured.api_base, "http://enkrypt.test");
}

#[test]
fn prompt_enkryptai_config_reads_the_timeout() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: '2.5'\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0].timeout,
        Duration::from_millis(2500)
    );
    let defaults = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n";
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(defaults)
    .expect("config");
    assert_eq!(
        loaded.sections.enkryptai_detection.guardrails[0].timeout,
        Duration::from_secs(600)
    );
}

#[test]
fn prompt_enkryptai_config_rejects_a_missing_api_key() {
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("missing key");
    assert!(error.to_string().contains("ENKRYPTAI_API_KEY"));
}

#[test]
fn prompt_enkryptai_config_uses_the_environment_for_an_empty_configured_key() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: ''\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0]
            .api_key
            .expose_secret(),
        "env-key"
    );
}

#[rstest]
#[case::integer("3", Duration::from_secs(3))]
#[case::decimal("0.5", Duration::from_millis(500))]
#[case::flag("true", Duration::from_secs(1))]
#[case::padded_text("' 7 '", Duration::from_secs(7))]
#[case::empty_text("''", Duration::from_secs(600))]
#[case::null("null", Duration::from_secs(600))]
fn prompt_enkryptai_config_reads_each_timeout_form(
    #[case] value: &str,
    #[case] expected: Duration,
) {
    let source = format!(
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: {value}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0].timeout,
        expected
    );
}

#[test]
fn prompt_enkryptai_config_rejects_a_negative_timeout() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: -1\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("negative timeout");
    assert!(
        error
            .to_string()
            .contains("timeout must be a finite nonnegative duration")
    );
}

#[test]
fn prompt_enkryptai_config_rejects_an_invalid_timeout() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: nope\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("invalid timeout");
    assert!(error.to_string().contains("timeout must be numeric"));
}

#[test]
fn prompt_enkryptai_config_treats_an_empty_environment_value_as_unset() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), String::new())]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let error = ConfigLoader { lookup }.load(source).expect_err("empty key");
    assert!(error.to_string().contains("ENKRYPTAI_API_KEY"));
}

#[test]
fn prompt_enkryptai_config_accepts_the_unused_detection_fields() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      policy_name: policy-a\n      deployment_name: deploy\n      block_on_violation: false\n      detectors:\n        nsfw:\n          enabled: true\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert_eq!(configured.policy_name.as_deref(), Some("policy-a"));
    assert_eq!(configured.deployment_name.as_deref(), Some("deploy"));
    assert!(!configured.block_on_violation);
    assert!(configured.detectors.is_some());
}

#[test]
fn prompt_enkryptai_config_treats_an_empty_policy_name_as_unset() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      policy_name: ''\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0].policy_name,
        None
    );
}

#[test]
fn prompt_enkryptai_config_never_shows_the_api_key_in_debug() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), "super-secret".to_owned())]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert!(!format!("{configured:?}").contains("super-secret"));
}

#[test]
fn prompt_enkryptai_config_keeps_other_guardrails_out() {
    let source = "guardrails:\n  - guardrail_name: other\n    litellm_params:\n      guardrail: lasso\n      api_key: key\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    let guardrails = &config.sections.enkryptai_detection.guardrails;
    assert_eq!(guardrails.len(), 1);
    assert_eq!(guardrails[0].guardrail_name, "guard");
}
