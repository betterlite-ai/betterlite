#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{DateTime, Utc};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{MirroredPrices, ParameterFlags, PtuDeclaration, RouterConstruction, Settings};
use crate::loader::{ConfigError, ConfigLoader};

fn lookup_of(environment: &[(&str, &str)]) -> BTreeMap<String, String> {
    environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn load(environment: &[(&str, &str)]) -> Settings {
    ConfigLoader {
        lookup: lookup_of(environment),
    }
    .load("{}")
    .expect("an empty config should load")
    .sections
    .deployment_construction
}

fn declared(
    model_info: &str,
    environment: &[(&str, &str)],
) -> Result<Vec<PtuDeclaration>, ConfigError> {
    let source = format!(
        "model_list:\n  - model_name: reserved-model\n    litellm_params:\n      model: openai/gpt-4o\n    model_info: {model_info}\n"
    );
    let loaded = ConfigLoader {
        lookup: lookup_of(environment),
    }
    .load(&source)?;
    Ok(loaded.sections.deployment_construction.deployments)
}

fn instant(text: &str) -> DateTime<Utc> {
    text.parse().expect("the test instant parses")
}

fn reservation() -> PtuDeclaration {
    PtuDeclaration {
        ptu_count: Some(2),
        cost_per_ptu_per_hour: Some(Decimal::new(35, 1)),
        ptu_effective_from: Some(instant("2026-01-01T00:00:00Z")),
        ptu_effective_to: Some(instant("2026-02-01T00:00:00Z")),
        db_model: Some(true),
        member_auto_router: None,
        created_at: None,
        updated_at: None,
        created_by: None,
        updated_by: None,
        litellm_params: ParameterFlags::default(),
        prices: MirroredPrices::default(),
    }
}

#[test]
fn mirrored_prices() {
    let rows = declared(
        "{output_cost_per_token: os.environ/OUT, input_cost_per_character: 2, output_cost_per_character: 3, cache_read_input_token_cost: 4, cache_creation_input_token_cost: 5, tiered_pricing: [{range: [1, 10], input_cost_per_token: 6, cache_creation_input_token_cost_above_1hr: 0.007, label: standard}]}",
        &[("OUT", "0.001")],
    ).unwrap();
    let prices = &rows[0].prices;
    assert_eq!(
        prices.tiers[0].metadata.get("label"),
        Some(&Json::Text("standard".to_owned()))
    );
    assert_eq!(prices.output_token, Some(Decimal::new(1, 3)));
    assert_eq!(prices.input_character, Some(Decimal::from(2_i32)));
    assert_eq!(prices.output_character, Some(Decimal::from(3_i32)));
    assert_eq!(prices.cache_read, Some(Decimal::from(4_i32)));
    assert_eq!(prices.cache_creation, Some(Decimal::from(5_i32)));
    assert_eq!(prices.tiers[0].input_token, Some(Decimal::from(6_i32)));
    assert_eq!(
        prices.tiers[0].cache_creation_hour,
        Some(Decimal::new(7, 3))
    );
    assert_eq!(
        prices.tiers[0].range,
        Some(vec![Decimal::ONE, Decimal::TEN])
    );
}

#[test]
fn mirrored_tier_precision() {
    let rows = declared(
        "{tiered_pricing: [{input_cost_per_token: 0.123456789012345678901, cache_creation_input_token_cost_above_1hr: 0.123456789012345678901, range: [0, 9007199254740993]}]}",
        &[],
    )
    .unwrap();
    let tier = &rows[0].prices.tiers[0];
    let exact = Decimal::from_str_exact("0.123456789012345678901").unwrap();
    assert_eq!(tier.input_token, Some(exact));
    assert_eq!(tier.cache_creation_hour, Some(exact));
    assert_eq!(
        tier.range,
        Some(vec![
            Decimal::ZERO,
            Decimal::from(0x0020_0000_0000_0001_i64)
        ])
    );
}

#[test]
fn stored_deployment_fields() {
    let source = "model_list:
  - model_name: plain
    litellm_params: {model: openai/gpt-4o}
  - model_name: stored
    litellm_params:
      model: openai/gpt-4o-mini
      allow_client_keepalive_override: true
      use_in_pass_through: false
      merge_reasoning_content_in_choices: os.environ/MERGE
    model_info:
      id: db-row
      db_model: true
      member_auto_router: os.environ/MEMBER
      created_at: '2026-01-01T00:00:00'
      updated_at: '2026-01-02T03:04:05Z'
      created_by: alex
      updated_by: os.environ/EDITOR";
    let lookup = lookup_of(&[("MERGE", "True"), ("MEMBER", "False"), ("EDITOR", "sam")]);
    let loaded = ConfigLoader { lookup }.load(source).unwrap();
    let rows = loaded.sections.deployment_construction.deployments;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], PtuDeclaration::default());
    let row = &rows[1];
    assert_eq!(row.db_model, Some(true));
    assert_eq!(row.member_auto_router, Some(false));
    assert_eq!(row.created_at, Some(instant("2026-01-01T00:00:00Z")));
    assert_eq!(row.updated_at, Some(instant("2026-01-02T03:04:05Z")));
    assert_eq!(row.created_by.as_deref(), Some("alex"));
    assert_eq!(row.updated_by.as_deref(), Some("sam"));
    assert_eq!(row.litellm_params.allow_keepalive_override, Some(true));
    assert_eq!(row.litellm_params.use_in_pass_through, Some(false));
    assert_eq!(row.litellm_params.merge_reasoning_content, Some(true));
}

#[rstest]
#[case::membership("model_info", "member_auto_router")]
#[case::created("model_info", "created_at")]
#[case::updated("model_info", "updated_at")]
#[case::keepalive("litellm_params", "allow_client_keepalive_override")]
#[case::pass_through("litellm_params", "use_in_pass_through")]
#[case::reasoning("litellm_params", "merge_reasoning_content_in_choices")]
fn invalid_stored_fields(#[case] group: &str, #[case] field: &str) {
    let info = if group == "model_info" {
        "    model_info:\n"
    } else {
        ""
    };
    let source = format!(
        "model_list:\n  - model_name: stored\n    litellm_params:\n      model: openai/gpt-4o\n{info}      {field}: invalid\n"
    );
    let lookup = lookup_of(&[]);
    let error = ConfigLoader { lookup }.load(&source).unwrap_err();
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("expected an invalid stored field");
    };
    assert_eq!(path, format!("model_list.0.{group}.{field}"));
}

#[test]
fn declared_ptu_values_load_from_literals() {
    let model_info = "{ptu_count: 2, cost_per_ptu_per_hour: 3.5, ptu_effective_from: \"2026-01-01T00:00:00Z\", ptu_effective_to: \"2026-02-01T00:00:00+00:00\", db_model: true}";
    assert_eq!(declared(model_info, &[]).unwrap(), vec![reservation()]);
}

#[test]
fn declared_ptu_values_load_from_references() {
    let model_info = "{ptu_count: os.environ/PTU_COUNT, cost_per_ptu_per_hour: os.environ/PTU_RATE, ptu_effective_from: os.environ/PTU_FROM, ptu_effective_to: os.environ/PTU_TO, db_model: os.environ/DB_MODEL}";
    let environment = [
        ("PTU_COUNT", "2"),
        ("PTU_RATE", "3.5"),
        ("PTU_FROM", "2026-01-01T00:00:00Z"),
        ("PTU_TO", "2026-02-01T00:00:00Z"),
        ("DB_MODEL", "True"),
    ];
    assert_eq!(
        declared(model_info, &environment).unwrap(),
        vec![reservation()]
    );
}

#[test]
fn declared_ptu_values_absent_load_as_unset() {
    assert_eq!(
        declared("{team_id: team-a}", &[]).unwrap(),
        vec![PtuDeclaration::default()]
    );
}

#[rstest]
#[case::negative("-1", -1)]
#[case::oversized("1000001", 1_000_001)]
fn declared_ptu_count_out_of_bounds_still_loads(#[case] count: &str, #[case] expected: i64) {
    let rows = declared(&format!("{{ptu_count: {count}}}"), &[]).unwrap();
    assert_eq!(rows[0].ptu_count, Some(expected));
}

#[rstest]
#[case::integer("1")]
#[case::quoted_text("\"true\"")]
fn declared_ptu_db_model_of_another_type_fails_with_its_path(#[case] value: &str) {
    let error = declared(&format!("{{db_model: {value}}}"), &[]).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::InvalidScalar { path, .. } if path == "model_list.0.model_info.db_model"
        ),
        "{error:?}"
    );
}

#[test]
fn declared_ptu_count_written_as_a_word_fails_with_its_path() {
    let error = declared("{ptu_count: two}", &[]).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::InvalidInteger { path, .. } if path == "model_list.0.model_info.ptu_count"
        ),
        "{error:?}"
    );
}

#[test]
fn declared_ptu_instant_that_does_not_parse_fails_with_its_path() {
    let error = declared("{ptu_effective_from: soon}", &[]).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::InvalidScalar { path, .. }
                if path == "model_list.0.model_info.ptu_effective_from"
        ),
        "{error:?}"
    );
}

#[test]
fn declared_ptu_count_reference_that_does_not_read_names_the_variable() {
    let error = declared("{ptu_count: os.environ/PTU_COUNT}", &[("PTU_COUNT", "two")]).unwrap_err();
    let shown = error.to_string();
    assert!(
        matches!(&error, ConfigError::Environment { .. }),
        "{error:?}"
    );
    assert!(shown.contains("PTU_COUNT"), "{shown}");
    assert!(!shown.contains("two"), "{shown}");
}

#[rstest]
#[case::production(&[("LITELLM_ENVIRONMENT", "production")], Some("production"))]
#[case::development(&[("LITELLM_ENVIRONMENT", "development")], Some("development"))]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging")
)]
#[case::neither_set(&[], None)]
fn construction_settings_load_from_the_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
) {
    let settings = load(environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
}

#[rstest]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")], None, true)]
#[case::attribution_on_padded(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, true)]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, false)]
#[case::unknown_text(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "yes")], None, false)]
#[case::empty_value(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "")], None, false)]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    true
)]
#[case::environment_named(&[("LITELLM_ENVIRONMENT", "staging")], Some("staging"), false)]
#[case::neither_set(&[], None, false)]
#[tokio::test]
async fn router_construction_reads_the_flag_and_the_environment_name(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_attribution: bool,
) {
    let map = lookup_of(environment);
    let construction = RouterConstruction::read(&SecretLookup::environment_only(), &map).await;
    assert_eq!(construction.environment.as_deref(), expected_environment);
    assert_eq!(construction.ptu_cost_attribution, expected_attribution);
    assert_eq!(construction.variables, map);
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load(&[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
}

#[tokio::test]
async fn router_construction_debug_never_prints_the_variables() {
    let map = BTreeMap::from([
        ("LITELLM_ENVIRONMENT".to_owned(), "staging".to_owned()),
        (
            "HOSTED_VLLM_API_KEY".to_owned(),
            "sk-vllm-secret".to_owned(),
        ),
    ]);
    let construction = RouterConstruction::read(&SecretLookup::environment_only(), &map).await;
    let described = format!("{construction:?}");
    assert!(described.starts_with("RouterConstruction {"));
    assert!(described.contains("ptu_cost_attribution: false"));
    assert!(described.contains("\"staging\""));
    assert!(!described.contains("sk-vllm-secret"));
    assert!(!described.contains("HOSTED_VLLM_API_KEY"));
}
