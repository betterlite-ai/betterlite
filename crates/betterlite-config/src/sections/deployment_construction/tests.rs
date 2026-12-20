#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, RwLock};

use betterlite_models::decisions::Json;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use super::{ResolveError, RouterConstruction, Settings, off_runtime};
use crate::loader::{ConfigError, ConfigLoader};

fn load(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .expect("the config should load")
        .sections
        .deployment_construction
}

#[rstest]
#[case::production(&[("LITELLM_ENVIRONMENT", "production")], Some("production"), None)]
#[case::development(&[("LITELLM_ENVIRONMENT", "development")], Some("development"), None)]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")], None, Some("true"))]
#[case::attribution_padded(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, Some(" TRUE "))]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, Some("false"))]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    Some("True")
)]
#[case::neither_set(&[], None, None)]
fn construction_settings_load_from_the_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_flag: Option<&str>,
) {
    let settings = load("{}", environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
    assert_eq!(
        settings
            .flag_environment
            .get("LITELLM_ENABLE_PTU_COST_ATTRIBUTION")
            .map(String::as_str),
        expected_flag
    );
    assert_eq!(
        settings
            .flag_environment
            .get("LITELLM_ENVIRONMENT")
            .map(String::as_str),
        expected_environment
    );
}

#[test]
fn the_flag_environment_keeps_only_the_names_the_router_reads() {
    let settings = load(
        "{}",
        &[
            ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true"),
            ("OPENAI_API_KEY", "sk-test"),
        ],
    );
    assert_eq!(
        settings.flag_environment,
        BTreeMap::from([(
            "LITELLM_ENABLE_PTU_COST_ATTRIBUTION".to_owned(),
            "true".to_owned()
        )])
    );
}

#[rstest]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, true)]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, false)]
#[case::unknown_text(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "yes")], None, false)]
#[case::empty_value(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "")], None, false)]
#[case::environment_named(&[("LITELLM_ENVIRONMENT", "staging")], Some("staging"), false)]
#[case::neither_set(&[], None, false)]
fn router_construction_reads_the_flag_and_the_environment_name(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_attribution: bool,
) {
    let map: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let construction = RouterConstruction::read(&SecretLookup::environment_only(), &map);
    assert_eq!(construction.environment.as_deref(), expected_environment);
    assert_eq!(construction.ptu_cost_attribution, expected_attribution);
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load("{}", &[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
}

const PTU_YAML: &str = "
model_list:
  - model_name: reserved
    model_info:
      ptu_count: -3
      cost_per_ptu_per_hour: 2.5
      ptu_effective_from: '2026-01-01T00:00:00Z'
      ptu_effective_to: os.environ/PTU_TO
      db_model: false
      team_id: os.environ/TEAM
      team_public_model_name: public-reserved
  - model_name: plain
  - model_name: referenced
    model_info:
      ptu_count: os.environ/PTU_COUNT
      team_id: os.environ/TEAM
  - model_name: oidc-dated
    model_info:
      ptu_effective_to: os.environ/oidc/env/PTU_TO
";

// Answers only the names it holds, as a configured custom secret manager does.
struct MapManager(BTreeMap<&'static str, &'static str>);

impl CustomSecretManager for MapManager {
    fn secret_manager_name(&self) -> &'static str {
        "map"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let answer = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { answer })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        Ok(self
            .0
            .get(secret_name)
            .map(|value| SecretString::from(*value)))
    }
}

fn lookup_with(answers: &[(&'static str, &'static str)]) -> SecretLookup {
    let handle: Arc<dyn CustomSecretManager> =
        Arc::new(MapManager(answers.iter().copied().collect()));
    let mut lookup = SecretLookup::environment_only();
    lookup.manager = Arc::new(RwLock::new(Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(handle),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    }))));
    lookup
}

#[test]
fn ptu_and_team_keys_load_through_the_config_loader_with_a_signed_count() {
    let settings = load(
        PTU_YAML,
        &[("TEAM", "team-a"), ("PTU_TO", "2026-02-01T00:00:00Z")],
    );
    assert_eq!(settings.deployments.len(), 4_usize);
    let resolved = settings.deployments[0]
        .resolve(
            &SecretLookup::environment_only(),
            &settings.reference_environment,
        )
        .unwrap();
    assert_eq!(
        resolved,
        vec![
            ("ptu_count", Json::Number(Number::from(-3_i64))),
            (
                "cost_per_ptu_per_hour",
                Json::Number(Number::from_f64(2.5_f64).unwrap())
            ),
            (
                "ptu_effective_from",
                Json::Text("2026-01-01T00:00:00Z".to_owned())
            ),
            (
                "ptu_effective_to",
                Json::Text("2026-02-01T00:00:00Z".to_owned())
            ),
            ("db_model", Json::Bool(false)),
            ("team_id", Json::Text("team-a".to_owned())),
            (
                "team_public_model_name",
                Json::Text("public-reserved".to_owned())
            ),
        ]
    );
    assert!(
        settings.deployments[1]
            .resolve(
                &SecretLookup::environment_only(),
                &settings.reference_environment
            )
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_reference_environment_keeps_only_the_referenced_process_values() {
    let settings = load(
        PTU_YAML,
        &[
            ("TEAM", "team-a"),
            ("PTU_COUNT", "4"),
            ("OPENAI_API_KEY", "sk-test"),
        ],
    );
    let captured: Vec<(&str, &str)> = settings
        .reference_environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.expose_secret()))
        .collect();
    assert_eq!(captured, vec![("PTU_COUNT", "4"), ("TEAM", "team-a")]);
}

#[test]
fn debug_names_the_captured_variables_without_their_values() {
    let settings = load(
        PTU_YAML,
        &[
            ("TEAM", "team-secret-value"),
            ("PTU_TO", "token-secret-value"),
        ],
    );
    let shown = format!("{settings:?}");
    assert!(shown.contains("\"PTU_TO\""), "{shown}");
    assert!(!shown.contains("team-secret-value"), "{shown}");
    assert!(!shown.contains("token-secret-value"), "{shown}");
}

// An oidc/env reference reads the variable it names, so the process value of PTU_TO is kept for it.
#[rstest]
#[case::process_value(&[("TEAM", "team-a"), ("PTU_TO", "2027-01-01T00:00:00Z")], Json::Text("2027-01-01T00:00:00Z".to_owned()))]
#[case::date_only(&[("TEAM", "team-a"), ("PTU_TO", "2027-01-01")], Json::Text("2027-01-01".to_owned()))]
fn an_oidc_env_reference_reads_the_named_process_value(
    #[case] environment: &[(&str, &str)],
    #[case] expected: Json,
) {
    let settings = load(PTU_YAML, environment);
    let resolved = settings.deployments[3]
        .resolve(
            &SecretLookup::environment_only(),
            &settings.reference_environment,
        )
        .unwrap();
    assert_eq!(resolved, vec![("ptu_effective_to", expected)]);
}

#[rstest]
#[case::manager_over_invalid_process(
    "not-a-number",
    Some(&[("PTU_COUNT", "7"), ("TEAM", "team-m")][..]),
    Json::Number(Number::from(7_i64)),
    Json::Text("team-m".to_owned())
)]
#[case::manager_count_and_a_missing_team(
    "1",
    Some(&[("PTU_COUNT", "3")][..]),
    Json::Number(Number::from(3_i64)),
    Json::Text("team-p".to_owned())
)]
#[case::process_without_a_manager(
    "4",
    None,
    Json::Number(Number::from(4_i64)),
    Json::Text("team-p".to_owned())
)]
fn a_manager_value_replaces_the_process_value_of_a_reference(
    #[case] process: &str,
    #[case] answers: Option<&[(&'static str, &'static str)]>,
    #[case] expected_count: Json,
    #[case] expected_team: Json,
) {
    let settings = load(PTU_YAML, &[("PTU_COUNT", process), ("TEAM", "team-p")]);
    let secrets = answers.map_or_else(SecretLookup::environment_only, lookup_with);
    let resolved = settings.deployments[2]
        .resolve(&secrets, &settings.reference_environment)
        .unwrap();
    assert_eq!(
        resolved,
        vec![("ptu_count", expected_count), ("team_id", expected_team)]
    );
}

// An f64 keeps about 17 significant digits, so a rate read through one would lose the tail.
#[rstest]
#[case::literal("0.1234567890123456789012345", &[])]
#[case::reference("os.environ/RATE", &[("RATE", "0.1234567890123456789012345")])]
fn a_long_fractional_rate_keeps_every_digit(
    #[case] written: &str,
    #[case] environment: &[(&str, &str)],
) {
    let source = format!(
        "model_list:\n  - model_name: reserved\n    model_info:\n      cost_per_ptu_per_hour: {written}\n"
    );
    let settings = load(&source, environment);
    let resolved = settings.deployments[0]
        .resolve(
            &SecretLookup::environment_only(),
            &settings.reference_environment,
        )
        .unwrap();
    let digits: Number = "0.1234567890123456789012345".parse().unwrap();
    assert_eq!(
        resolved,
        vec![("cost_per_ptu_per_hour", Json::Number(digits))]
    );
}

#[rstest]
#[case::lower("true", true)]
#[case::capitalized("True", true)]
#[case::upper("FALSE", false)]
#[case::yes("yes", true)]
#[case::no("no", false)]
#[case::on("on", true)]
#[case::off("off", false)]
fn a_yaml_boolean_reads_in_each_spelling(#[case] written: &str, #[case] expected: bool) {
    let source = format!(
        "model_list:\n  - model_name: reserved\n    model_info:\n      db_model: {written}\n"
    );
    let settings = load(&source, &[]);
    let resolved = settings.deployments[0]
        .resolve(
            &SecretLookup::environment_only(),
            &settings.reference_environment,
        )
        .unwrap();
    assert_eq!(resolved, vec![("db_model", Json::Bool(expected))]);
}

#[rstest]
#[case::list_count("ptu_count: [1]")]
#[case::object_rate("cost_per_ptu_per_hour: {hourly: 2}")]
#[case::text_count("ptu_count: many")]
#[case::text_flag("db_model: maybe")]
fn a_value_of_the_wrong_type_fails_the_load(#[case] field: &str) {
    let source = format!("model_list:\n  - model_name: reserved\n    model_info:\n      {field}\n");
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .expect_err("a model_info field outside its type fails the load");
    assert!(matches!(error, ConfigError::Yaml { .. }), "{error}");
}

// resolve_oidc_file_path reads LITELLM_OIDC_ALLOWED_CREDENTIAL_DIRS from the process, so the capture keeps it beside the referenced name.
#[test]
fn an_oidc_file_reference_reads_under_the_configured_credential_directory() {
    let directory = tempfile::tempdir().unwrap();
    let token = directory.path().join("ptu_to");
    fs::write(&token, "2027-01-01T00:00:00Z").unwrap();
    let allowed = directory.path().to_str().unwrap();
    let source = format!(
        "model_list:\n  - model_name: reserved\n    model_info:\n      ptu_effective_to: os.environ/oidc/file/{}\n",
        token.to_str().unwrap()
    );
    let settings = load(
        &source,
        &[("LITELLM_OIDC_ALLOWED_CREDENTIAL_DIRS", allowed)],
    );
    let resolved = settings.deployments[0]
        .resolve(
            &SecretLookup::environment_only(),
            &settings.reference_environment,
        )
        .unwrap();
    assert_eq!(
        resolved,
        vec![(
            "ptu_effective_to",
            Json::Text("2027-01-01T00:00:00Z".to_owned())
        )]
    );
}

#[test]
fn an_oidc_error_is_distinct_from_an_unset_variable() {
    let settings = load(PTU_YAML, &[("TEAM", "team-a")]);
    let lookup = SecretLookup::environment_only();
    let error = settings.deployments[3]
        .resolve(&lookup, &settings.reference_environment)
        .unwrap_err();
    assert!(matches!(error, ResolveError::Lookup(_)));
    let fields = settings.deployments[0]
        .resolve(&lookup, &settings.reference_environment)
        .unwrap();
    assert!(fields.contains(&("ptu_effective_to", Json::Null)));
}

#[rstest]
#[case::count("ptu_count", "True")]
#[case::text_count("ptu_count", "secret-value")]
#[case::rate("cost_per_ptu_per_hour", "secret-value")]
#[case::rate_with_separator("cost_per_ptu_per_hour", "1_000")]
#[case::flag("db_model", "secret-value")]
#[case::start("ptu_effective_from", "secret-value")]
#[case::end("ptu_effective_to", "2026-02-31")]
fn invalid_manager_values_name_the_field_without_disclosing_the_value(
    #[case] field: &str,
    #[case] invalid: &'static str,
) {
    let source = format!(
        "model_list:\n  - model_name: reserved\n    model_info:\n      {field}: os.environ/VALUE\n"
    );
    let settings = load(&source, &[]);
    let lookup = lookup_with(&[("VALUE", invalid)]);
    let error = settings.deployments[0]
        .resolve(&lookup, &settings.reference_environment)
        .unwrap_err();
    assert!(error.to_string().contains(field));
    assert!(!format!("{error:?}").contains(invalid));
}

#[test]
fn empty_values_are_unset_and_dates_are_checked_even_when_literal() {
    let settings = load(
        "model_list:\n  - model_name: reserved\n    model_info: {ptu_count: os.environ/COUNT, db_model: os.environ/DB}\n",
        &[("COUNT", ""), ("DB", "  ")],
    );
    let lookup = SecretLookup::environment_only();
    let fields = settings.deployments[0]
        .resolve(&lookup, &settings.reference_environment)
        .unwrap();
    assert_eq!(
        fields,
        vec![("ptu_count", Json::Null), ("db_model", Json::Null)]
    );
    let invalid = load(
        "model_list:\n  - model_name: reserved\n    model_info: {ptu_effective_to: invalid}\n",
        &[],
    );
    let error = invalid.deployments[0]
        .resolve(&lookup, &invalid.reference_environment)
        .unwrap_err();
    assert!(error.to_string().contains("ptu_effective_to"));
}

#[test]
fn the_reader_returns_the_result_of_a_borrowed_lookup() {
    let secrets = lookup_with(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True")]);
    let result = off_runtime(|| RouterConstruction::read(&secrets, &BTreeMap::new())).unwrap();
    assert!(result.ptu_cost_attribution);
}

#[test]
fn manager_values_keep_negative_and_zero_terms_typed() {
    let settings = load(
        "model_list:\n  - model_name: reserved\n    model_info: {ptu_count: os.environ/COUNT, cost_per_ptu_per_hour: os.environ/RATE, db_model: os.environ/DB}\n",
        &[],
    );
    let secrets = lookup_with(&[("COUNT", " -1 "), ("RATE", "0"), ("DB", "True")]);
    let fields = settings.deployments[0]
        .resolve(&secrets, &settings.reference_environment)
        .unwrap();
    assert_eq!(
        fields,
        vec![
            ("ptu_count", Json::Number(Number::from(-1_i64))),
            ("cost_per_ptu_per_hour", Json::Number(Number::from(0_i64))),
            ("db_model", Json::Bool(true)),
        ]
    );
}

#[rstest]
#[case::one(" 1 ", true)]
#[case::zero("0", false)]
#[case::mixed_case("oN", true)]
fn manager_database_flags_use_the_shared_parser(
    #[case] value: &'static str,
    #[case] expected: bool,
) {
    let settings = load(
        "model_list:\n  - model_name: reserved\n    model_info: {db_model: os.environ/DB}\n",
        &[],
    );
    let lookup = lookup_with(&[("DB", value)]);
    let fields = settings.deployments[0]
        .resolve(&lookup, &settings.reference_environment)
        .unwrap();
    assert_eq!(fields, vec![("db_model", Json::Bool(expected))]);
}
