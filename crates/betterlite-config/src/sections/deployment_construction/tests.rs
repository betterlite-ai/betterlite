#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{DateTime, Utc};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

fn load_source(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.deployment_construction)
}

fn load(environment: &[(&str, &str)]) -> Settings {
    load_source("{}", environment).expect("an empty config should load")
}

fn model_source(field: &str) -> String {
    format!(
        "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      {field}\n"
    )
}

fn environment_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[rstest]
#[case::production(
    &[("LITELLM_ENVIRONMENT", "production")],
    Some("production"),
    &[("LITELLM_ENVIRONMENT", "production")]
)]
#[case::development(
    &[("LITELLM_ENVIRONMENT", "development")],
    Some("development"),
    &[("LITELLM_ENVIRONMENT", "development")]
)]
#[case::attribution_on(
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")],
    None,
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")]
)]
#[case::attribution_on_padded(
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")],
    None,
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")]
)]
#[case::attribution_off(
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")],
    None,
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")]
)]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ]
)]
#[case::neither_set(&[], None, &[])]
#[case::unrelated_variable(&[("PATH", "/usr/bin")], None, &[])]
fn construction_settings_load_the_flag_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_flag_environment: &[(&str, &str)],
) {
    let settings = load(environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
    assert_eq!(
        settings.flag_environment,
        environment_map(expected_flag_environment)
    );
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load(&[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
    assert_eq!(
        settings.flag_environment,
        environment_map(&[("LITELLM_ENVIRONMENT", "")])
    );
}

#[test]
fn ptu_model_info_fields_load_as_typed_values() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: azure/gpt-4o\n    model_info:\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n      ptu_effective_to: \"2026-06-01T00:00:00Z\"\n      db_model: true\n";
    let settings = load_source(source, &[]).expect("typed PTU fields load");
    let deployment = &settings.deployments[0];
    assert_eq!(deployment.ptu_count, Some(10));
    assert_eq!(
        deployment.cost_per_ptu_per_hour,
        Some(Decimal::from_str_exact("2.5").expect("literal decimal"))
    );
    assert_eq!(
        deployment.ptu_effective_from,
        Some(
            "2026-01-01T00:00:00Z"
                .parse::<DateTime<Utc>>()
                .expect("literal instant")
        )
    );
    assert_eq!(
        deployment.ptu_effective_to,
        Some(
            "2026-06-01T00:00:00Z"
                .parse::<DateTime<Utc>>()
                .expect("literal instant")
        )
    );
    assert_eq!(deployment.db_model, Some(true));
}

#[test]
fn ptu_model_info_fields_export_router_entries() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: azure/gpt-4o\n    model_info:\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n      ptu_effective_to: \"2026-06-01T00:00:00Z\"\n      db_model: true\n";
    let settings = load_source(source, &[]).expect("typed PTU fields load");
    let deployment = &settings.deployments[0];
    assert_eq!(
        deployment.entry_fields(),
        vec![
            ("ptu_count", Json::Number(Number::from(10_u32))),
            (
                "cost_per_ptu_per_hour",
                Json::Number("2.5".parse().expect("literal number"))
            ),
            (
                "ptu_effective_from",
                Json::Text("2026-01-01T00:00:00Z".to_owned())
            ),
            (
                "ptu_effective_to",
                Json::Text("2026-06-01T00:00:00Z".to_owned())
            ),
            ("db_model", Json::Bool(true)),
        ]
    );
}

#[test]
fn ptu_model_info_fields_resolve_environment_references() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: azure/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT\n      cost_per_ptu_per_hour: os.environ/PTU_RATE\n      ptu_effective_from: os.environ/PTU_FROM\n      ptu_effective_to: os.environ/PTU_TO\n      db_model: os.environ/DB_MODEL\n";
    let environment = [
        ("PTU_COUNT", "12"),
        ("PTU_RATE", "3.25"),
        ("PTU_FROM", "2026-01-01T00:00:00Z"),
        ("PTU_TO", "2026-02-01T00:00:00Z"),
        ("DB_MODEL", "yes"),
    ];
    let settings = load_source(source, &environment).expect("environment references load");
    let deployment = &settings.deployments[0];
    assert_eq!(deployment.ptu_count, Some(12));
    assert_eq!(
        deployment.cost_per_ptu_per_hour,
        Some(Decimal::from_str_exact("3.25").expect("literal decimal"))
    );
    assert_eq!(
        deployment.ptu_effective_from,
        Some(
            "2026-01-01T00:00:00Z"
                .parse::<DateTime<Utc>>()
                .expect("literal instant")
        )
    );
    assert_eq!(deployment.db_model, Some(true));
}

#[rstest]
#[case::ptu_count("ptu_count: os.environ/PTU_COUNT", "PTU_COUNT", &[])]
#[case::cost_per_ptu_per_hour("cost_per_ptu_per_hour: os.environ/PTU_RATE", "PTU_RATE", &[])]
#[case::ptu_effective_from(
    "ptu_effective_from: os.environ/PTU_FROM",
    "PTU_FROM",
    &[]
)]
#[case::ptu_effective_to("ptu_effective_to: os.environ/PTU_TO", "PTU_TO", &[])]
#[case::db_model("db_model: os.environ/DB_MODEL", "DB_MODEL", &[])]
#[case::empty_count("ptu_count: os.environ/PTU_COUNT", "PTU_COUNT", &[("PTU_COUNT", " ")])]
#[case::empty_from("ptu_effective_from: os.environ/PTU_FROM", "PTU_FROM", &[("PTU_FROM", " ")])]
fn missing_or_empty_environment_reference_leaves_the_field_unset(
    #[case] field: &str,
    #[case] _variable: &str,
    #[case] environment: &[(&str, &str)],
) {
    let settings = load_source(&model_source(field), environment).expect("unset reference loads");
    assert_eq!(settings.deployments, vec![super::Deployment::default()]);
    assert!(settings.deployments[0].entry_fields().is_empty());
}

#[test]
fn blank_environment_reference_leaves_the_bound_unset() {
    let settings = load_source(
        &model_source("ptu_effective_from: os.environ/PTU_FROM"),
        &[("PTU_FROM", " ")],
    )
    .expect("a blank reference loads");
    assert_eq!(settings.deployments, vec![super::Deployment::default()]);
    assert!(settings.deployments[0].entry_fields().is_empty());
}

#[rstest]
#[case::null_count("ptu_count: null")]
#[case::null_rate("cost_per_ptu_per_hour: null")]
#[case::null_from("ptu_effective_from: null")]
#[case::null_to("ptu_effective_to: null")]
#[case::null_db_model("db_model: null")]
#[case::unrelated_key("id: dep-1")]
fn unset_ptu_model_info_fields_leave_the_deployment_empty(#[case] field: &str) {
    let settings = load_source(&model_source(field), &[]).expect("unset field loads");
    assert_eq!(settings.deployments, vec![super::Deployment::default()]);
}

#[rstest]
#[case::count_text("ptu_count: many", "ptu_count")]
#[case::count_float("ptu_count: 1.5", "ptu_count")]
#[case::count_bool("ptu_count: true", "ptu_count")]
#[case::count_negative("ptu_count: -1", "ptu_count")]
#[case::count_list("ptu_count: [1]", "ptu_count")]
#[case::rate_text("cost_per_ptu_per_hour: \"1.5\"", "cost_per_ptu_per_hour")]
#[case::rate_bool("cost_per_ptu_per_hour: true", "cost_per_ptu_per_hour")]
#[case::from_number("ptu_effective_from: 42", "ptu_effective_from")]
#[case::from_invalid("ptu_effective_from: soon", "ptu_effective_from")]
#[case::to_list("ptu_effective_to: []", "ptu_effective_to")]
#[case::db_model_text("db_model: \"true\"", "db_model")]
#[case::db_model_number("db_model: 1", "db_model")]
fn invalid_ptu_model_info_types_are_rejected(#[case] field: &str, #[case] key: &str) {
    let error = load_source(&model_source(field), &[])
        .expect_err("a wrong model_info type must fail the config boundary");
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("invalid types are reported as invalid scalars");
    };
    assert_eq!(path, format!("model_list.0.model_info.{key}"));
}

#[test]
fn malformed_ptu_count_is_rejected() {
    let error = load_source(&model_source("ptu_count: many"), &[])
        .expect_err("a nonnumeric ptu_count must fail the config boundary");
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { ref path, .. } if path == "model_list.0.model_info.ptu_count"
    ));
}

#[rstest]
#[case::count_invalid(
    "ptu_count: os.environ/PTU_COUNT",
    &[("PTU_COUNT", "many")],
    "PTU_COUNT"
)]
#[case::rate_invalid(
    "cost_per_ptu_per_hour: os.environ/PTU_RATE",
    &[("PTU_RATE", "many")],
    "PTU_RATE"
)]
#[case::db_model_invalid(
    "db_model: os.environ/DB_MODEL",
    &[("DB_MODEL", "maybe")],
    "DB_MODEL"
)]
fn invalid_environment_reference_values_are_rejected(
    #[case] field: &str,
    #[case] environment: &[(&str, &str)],
    #[case] variable: &str,
) {
    let error = load_source(&model_source(field), environment)
        .expect_err("an unchecked environment value must fail conversion");
    assert!(
        matches!(&error, ConfigError::Environment { .. }) && error.to_string().contains(variable),
        "unexpected error: {error}"
    );
}

#[test]
fn invalid_environment_reference_instant_is_rejected() {
    let error = load_source(
        &model_source("ptu_effective_from: os.environ/PTU_FROM"),
        &[("PTU_FROM", "not-a-date")],
    )
    .expect_err("a bad instant in the environment fails conversion");
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { ref path, .. }
            if path == "model_list.0.model_info.ptu_effective_from"
    ));
}

#[test]
fn deployments_stay_aligned_with_model_list() {
    let source = "model_list:\n  - model_name: first\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 4\n      cost_per_ptu_per_hour: 2\n      ptu_effective_from: \"2026-01-01\"\n  - model_name: second\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      db_model: true\n";
    let settings = load_source(source, &[]).expect("both deployments load");
    assert_eq!(settings.deployments.len(), 2);
    assert_eq!(settings.deployments[0].ptu_count, Some(4));
    assert_eq!(
        settings.deployments[0].cost_per_ptu_per_hour,
        Some(Decimal::from(2_i64))
    );
    assert_eq!(settings.deployments[1].ptu_count, None);
    assert_eq!(settings.deployments[1].db_model, Some(true));
}

#[test]
fn unknown_model_info_keys_stay_unsupported() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n      vendor_field: true\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("the unknown model_info key stays unsupported");
    let ConfigError::Unsupported { paths } = error else {
        panic!("unknown keys are reported as unsupported");
    };
    assert_eq!(paths, ["model_list.0.model_info.vendor_field".to_owned()]);
}

#[test]
fn resolve_with_resolves_environment_references() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT\n      cost_per_ptu_per_hour: os.environ/PTU_RATE\n      ptu_effective_from: os.environ/PTU_FROM\n";
    let settings = load_source(source, &[]).expect("raw references load");
    let environment = environment_map(&[
        ("PTU_COUNT", "12"),
        ("PTU_RATE", "3.25"),
        ("PTU_FROM", "2026-01-01T00:00:00Z"),
    ]);
    let resolved = settings.resolve_with(&SecretLookup::environment_only(), &environment);
    let [Some(deployment)] = resolved.as_slice() else {
        panic!("the deployment resolves");
    };
    assert_eq!(deployment.ptu_count, Some(12));
    assert_eq!(
        deployment.cost_per_ptu_per_hour,
        Some(Decimal::from_str_exact("3.25").expect("literal decimal"))
    );
    assert_eq!(
        deployment.ptu_effective_from,
        Some(
            "2026-01-01T00:00:00Z"
                .parse::<DateTime<Utc>>()
                .expect("literal instant")
        )
    );
}

#[test]
fn resolve_with_returns_none_for_an_invalid_reference() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT\n";
    let settings = load_source(source, &[]).expect("raw reference loads");
    let environment = environment_map(&[("PTU_COUNT", "many")]);
    let resolved = settings.resolve_with(&SecretLookup::environment_only(), &environment);
    assert_eq!(resolved.len(), 1);
    assert!(resolved[0].is_none());
}

#[test]
fn bounds_valid_checks_the_ptu_limits_and_window() {
    let deployment = super::Deployment {
        ptu_count: Some(1_000_000_u32),
        cost_per_ptu_per_hour: Some(Decimal::from(1_000_000_i64)),
        ptu_effective_from: Some(
            "2026-01-01T00:00:00Z"
                .parse::<DateTime<Utc>>()
                .expect("literal instant"),
        ),
        ptu_effective_to: Some(
            "2026-06-01T00:00:00Z"
                .parse::<DateTime<Utc>>()
                .expect("literal instant"),
        ),
        db_model: None,
    };
    assert!(deployment.bounds_valid());
    let mut too_many = deployment.clone();
    too_many.ptu_count = Some(1_000_001_u32);
    assert!(!too_many.bounds_valid());
    let mut zero_count = deployment.clone();
    zero_count.ptu_count = Some(0_u32);
    assert!(!zero_count.bounds_valid());
    let mut negative_rate = deployment.clone();
    negative_rate.cost_per_ptu_per_hour = Some(Decimal::from(-1_i64));
    assert!(!negative_rate.bounds_valid());
    let mut inverted = deployment;
    inverted.ptu_effective_to = Some(
        "2026-01-01T00:00:00Z"
            .parse::<DateTime<Utc>>()
            .expect("literal instant"),
    );
    assert!(!inverted.bounds_valid());
}
