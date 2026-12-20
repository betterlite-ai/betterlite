use std::collections::BTreeMap;
use std::fs::write;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::deployment_construction::{
    LITELLM_ENVIRONMENT_ENV_VAR, RouterConstruction,
};
use betterlite_config::types::{Config, RouterSettings};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use serde_json::Number;

use super::{capture_logs, load_config, lookup_answering};
use crate::proxy_router::parts::{RouterParts, lay_deferred_info};
use crate::proxy_router::router::ProxyRouter;

const CUSTOM_INPUT_COST: f64 = 0.001;

fn parts(
    entries: Vec<ModelEntry>,
    environment: Option<&str>,
    timezones: TimeZoneDatabase,
) -> RouterParts {
    RouterParts {
        entries,
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        construction: RouterConstruction {
            environment: environment.map(str::to_owned),
            ptu_cost_attribution: false,
        },
        timezones,
    }
}

fn params(model: &str) -> JsonObject {
    JsonObject::from_iter([("model".to_owned(), Json::Text(model.to_owned()))])
}

fn entry(model_name: &str, litellm_params: JsonObject, model_info: JsonObject) -> ModelEntry {
    ModelEntry {
        model_name: model_name.to_owned(),
        litellm_params,
        model_info,
        extra: JsonObject::new(),
    }
}

fn plain(model_name: &str, model: &str) -> ModelEntry {
    entry(model_name, params(model), JsonObject::new())
}

fn build(entries: Vec<ModelEntry>) -> ProxyRouter {
    ProxyRouter::build(parts(entries, None, TimeZoneDatabase::from_env()))
        .expect("the router builds")
}

fn object<'map>(fields: &'map JsonObject, key: &str) -> &'map JsonObject {
    match fields.get(key) {
        Some(Json::Object(entry)) => entry,
        other => panic!("expected an object under {key}, got {other:?}"),
    }
}

fn number(entry: &JsonObject, field: &str) -> Option<f64> {
    match entry.get(field) {
        Some(Json::Number(value)) => value.as_f64(),
        _ => None,
    }
}

fn positive_number(entry: &JsonObject, field: &str) -> bool {
    number(entry, field).is_some_and(|value| value > 0.0_f64)
}

#[test]
fn unknown_provider_is_queued() {
    let router = build(vec![plain("mystery", "no-such-provider/mystery")]);
    let snapshot = router.catalog_snapshot();
    assert!(snapshot.models.is_empty());
    assert_eq!(snapshot.provider_unresolved.len(), 1);
    assert_eq!(snapshot.provider_unresolved[0].model_name, "mystery");
    assert_eq!(
        snapshot.provider_unresolved[0].litellm_params.get("model"),
        Some(&Json::Text("no-such-provider/mystery".to_owned()))
    );
    assert_eq!(
        snapshot
            .model_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["mystery"]
    );
}

#[test]
fn prompt_management_model_skips_the_check() {
    let router = build(vec![plain("support", "langfuse/support-prompt")]);
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "support");
    assert!(snapshot.provider_unresolved.is_empty());
}

#[test]
fn deployment_pricing_registered_by_id() {
    let mut litellm_params = params("gpt-4o");
    litellm_params.insert(
        "input_cost_per_token".to_owned(),
        Json::Number(Number::from_f64(CUSTOM_INPUT_COST).expect("the price is a number")),
    );
    let model_info =
        JsonObject::from_iter([("id".to_owned(), Json::Text("deploy-price".to_owned()))]);
    let router = build(vec![entry("price-chat", litellm_params, model_info)]);
    let registry = router.registry.lock().unwrap();
    let by_id = object(&registry.model_cost, "deploy-price");
    assert_eq!(
        number(by_id, "input_cost_per_token"),
        Some(CUSTOM_INPUT_COST)
    );
    // the bundled cache rate came from RouterModelInfo's litellm.get_model_info, not from the payload
    assert!(positive_number(by_id, "cache_read_input_token_cost"));
    let shared = object(&registry.model_cost, "gpt-4o");
    assert!(positive_number(shared, "input_cost_per_token"));
    assert_ne!(
        number(shared, "input_cost_per_token"),
        Some(CUSTOM_INPUT_COST)
    );
    drop(registry);
    assert!(router.cost_map.entries.contains_key("deploy-price"));
    assert!(router.cost_map.entries.contains_key("gpt-4o"));
}

#[test]
fn mapped_model_keeps_the_bundled_prices() {
    let router = build(vec![plain("mapped-chat", "gpt-4o")]);
    let snapshot = router.catalog_snapshot();
    let identifier = snapshot.models[0].id().expect("the deployment keeps an id");
    let registry = router.registry.lock().unwrap();
    // litellm.get_model_info named the bundled entry for the shared registration key
    let mapped = object(&registry.model_cost, "gpt-4o");
    assert_eq!(
        mapped.get("litellm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    assert!(positive_number(mapped, "input_cost_per_token"));
    assert!(registry.model_cost.contains_key(identifier));
    drop(registry);
    assert!(router.cost_map.entries.contains_key("gpt-4o"));
    assert!(router.cost_map.entries.contains_key(identifier));
}

#[test]
fn inactive_environment_is_skipped() {
    let mut model_info =
        JsonObject::from_iter([("id".to_owned(), Json::Text("env-deployment".to_owned()))]);
    model_info.insert(
        "supported_environments".to_owned(),
        Json::List(vec![Json::Text("production".to_owned())]),
    );
    let (logs, _guard) = capture_logs();
    let router_parts = parts(
        vec![entry("env-chat", params("openai/gpt-4o"), model_info)],
        Some("development"),
        TimeZoneDatabase::from_env(),
    );
    let router = ProxyRouter::build(router_parts).expect("the router builds");
    let snapshot = router.catalog_snapshot();
    assert!(snapshot.models.is_empty());
    assert_eq!(
        snapshot
            .model_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["env-chat"]
    );
    assert!(logs.contents().contains(
        "Ignoring deployment env-chat as it is not active for environment ['production']"
    ));
    // registration runs before the environment gate, so the skipped deployment's entry stays
    assert!(
        router
            .registry
            .lock()
            .unwrap()
            .model_cost
            .contains_key("env-deployment")
    );
}

#[test]
fn invalid_tag_regex_is_skipped() {
    let mut litellm_params = params("openai/gpt-4o");
    litellm_params.insert(
        "tag_regex".to_owned(),
        Json::List(vec![Json::Text("(".to_owned())]),
    );
    let (logs, _guard) = capture_logs();
    let router = build(vec![entry("regex-chat", litellm_params, JsonObject::new())]);
    assert!(router.catalog_snapshot().models.is_empty());
    assert!(
        logs.contents()
            .contains("Invalid regex in tag_regex for model 'regex-chat'")
    );
}

#[test]
fn invalid_access_windows_are_skipped() {
    let model_info = JsonObject::from_iter([(
        "access_windows".to_owned(),
        Json::Text("not-a-list".to_owned()),
    )]);
    let (logs, _guard) = capture_logs();
    let router = build(vec![entry(
        "reserved-chat",
        params("openai/gpt-4o"),
        model_info,
    )]);
    assert!(router.catalog_snapshot().models.is_empty());
    assert!(
        logs.contents()
            .contains("invalid model_info.access_windows")
    );
}

fn windowed_entry(timezone: &str) -> ModelEntry {
    let window = JsonObject::from_iter([
        ("start".to_owned(), Json::Text("09:00".to_owned())),
        ("end".to_owned(), Json::Text("17:00".to_owned())),
        ("timezone".to_owned(), Json::Text(timezone.to_owned())),
        (
            "team_ids".to_owned(),
            Json::List(vec![Json::Text("team-a".to_owned())]),
        ),
    ]);
    let model_info = JsonObject::from_iter([(
        "access_windows".to_owned(),
        Json::List(vec![Json::Object(window)]),
    )]);
    entry("windowed-chat", params("openai/gpt-4o"), model_info)
}

#[test]
fn build_checks_access_windows_against_the_injected_zone_database() {
    let folder = tempfile::tempdir().unwrap();
    let (_, bytes) = jiff_tzdb::get("Europe/Berlin").unwrap();
    write(folder.path().join("InjectedZone"), bytes).unwrap();
    let injected = TimeZoneDatabase::from_dir(folder.path()).unwrap();
    let router = ProxyRouter::build(parts(vec![windowed_entry("InjectedZone")], None, injected))
        .expect("the router builds");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "windowed-chat");
    let (logs, _guard) = capture_logs();
    let skipped = ProxyRouter::build(parts(
        vec![windowed_entry("InjectedZone")],
        None,
        TimeZoneDatabase::none(),
    ))
    .expect("the router builds while skipping the deployment");
    assert!(skipped.catalog_snapshot().models.is_empty());
    assert!(
        logs.contents()
            .contains("0.timezone: unknown IANA timezone 'InjectedZone'")
    );
}

#[test]
fn from_config_uses_the_host_zone_database() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("the config loads");
    let mut parts = RouterParts::from_config(&config, false);
    parts.entries = vec![windowed_entry("UTC")];
    let router = ProxyRouter::build(parts).expect("the router builds");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "windowed-chat");
}

#[test]
fn a_credential_for_another_provider_warns() {
    let mut litellm_params = params("openai/gpt-4o");
    litellm_params.insert(
        "aws_region_name".to_owned(),
        Json::Text("us-east-1".to_owned()),
    );
    let (logs, _guard) = capture_logs();
    let router = build(vec![entry(
        "mismatch-chat",
        litellm_params,
        JsonObject::new(),
    )]);
    assert_eq!(router.catalog_snapshot().models.len(), 1);
    assert!(logs.contents().contains(
        "Deployment 'mismatch-chat' sets [\"aws_region_name\"] but 'model=openai/gpt-4o' resolves to provider 'openai', which ignores them."
    ));
}

#[test]
fn a_custom_provider_that_ignores_credentials_warns() {
    let mut litellm_params = params("no-such-provider/mystery");
    litellm_params.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("openai".to_owned()),
    );
    litellm_params.insert(
        "aws_region_name".to_owned(),
        Json::Text("us-east-1".to_owned()),
    );
    let (logs, _guard) = capture_logs();
    let _router = build(vec![entry(
        "custom-chat",
        litellm_params,
        JsonObject::new(),
    )]);
    assert!(logs.contents().contains(
        "Deployment 'custom-chat' sets [\"aws_region_name\"] but 'model=no-such-provider/mystery' resolves to provider 'openai', which ignores them."
    ));
}

#[test]
fn the_skip_log_line() {
    let (logs, _guard) = capture_logs();
    let mut unsupported = params("mystery");
    unsupported.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("mystery-provider".to_owned()),
    );
    let router = build(vec![
        plain("mystery", "no-such-provider/mystery"),
        entry("unsupported", unsupported, JsonObject::new()),
    ]);
    let contents = logs.contents();
    assert!(contents.contains(
        "Error creating deployment: litellm.BadRequestError: LLM Provider NOT provided. Pass in the LLM provider you are trying to call. You passed model=no-such-provider/mystery, ignoring and continuing with other deployments."
    ));
    assert!(contents.contains(
        "Error creating deployment: Unsupported provider - mystery-provider, ignoring and continuing with other deployments."
    ));
    // registration precedes the provider check, so the unresolved deployment's entry is already there
    assert!(
        router
            .registry
            .lock()
            .unwrap()
            .model_cost
            .contains_key("no-such-provider/mystery")
    );
    assert!(
        router
            .catalog_snapshot()
            .provider_unresolved
            .iter()
            .any(|input| input.model_name == "mystery")
    );
}

#[test]
fn from_config_reads_the_environment_flag_and_prefers_the_manager() {
    let environment =
        BTreeMap::from([(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), "true".to_owned())]);
    let config = load_config();
    let environment_only = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &environment,
    )
    .unwrap();
    assert!(environment_only.construction.ptu_cost_attribution);
    let manager_false = RouterParts::from_shared(
        &config,
        false,
        &lookup_answering(&[(PTU_COST_ATTRIBUTION_ENV_VAR, "false")]),
        &environment,
    )
    .unwrap();
    assert!(!manager_false.construction.ptu_cost_attribution);
}

#[test]
fn from_config_carries_the_configured_environment() {
    let environment = BTreeMap::from([(
        LITELLM_ENVIRONMENT_ENV_VAR.to_owned(),
        "production".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("the config loads");
    let parts = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &environment,
    )
    .unwrap();
    assert_eq!(
        parts.construction.environment.as_deref(),
        Some("production")
    );
}

#[test]
fn from_config_without_a_lookup_reads_the_loaded_environment() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            (PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), "True".to_owned()),
            (LITELLM_ENVIRONMENT_ENV_VAR.to_owned(), "staging".to_owned()),
        ]),
    }
    .load("{}")
    .expect("the config loads");
    let parts = RouterParts::from_config(&config, false);
    assert!(parts.construction.ptu_cost_attribution);
    assert_eq!(parts.construction.environment.as_deref(), Some("staging"));
    let unset = RouterParts::from_config(&load_config(), false);
    assert!(!unset.construction.ptu_cost_attribution);
    assert_eq!(unset.construction.environment, None);
}

const RESERVED: &str = "
model_list:
  - model_name: reserved-internal
    litellm_params: {model: openai/gpt-4o}
    model_info:
      id: reserved-id
      ptu_count: os.environ/PTU_COUNT
      cost_per_ptu_per_hour: 3
      ptu_effective_from: '2026-01-01T00:00:00Z'
      db_model: false
      team_id: os.environ/TEAM
      team_public_model_name: public-reserved
";

fn reserved_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::from([
            ("PTU_COUNT".to_owned(), "not-a-count".to_owned()),
            ("TEAM".to_owned(), "team-a".to_owned()),
        ]),
    }
    .load(RESERVED)
    .expect("the reserved config loads")
}

#[test]
fn from_shared_lays_the_manager_resolved_ptu_and_team_fields() {
    let parts = RouterParts::from_shared(
        &reserved_config(),
        false,
        &lookup_answering(&[("PTU_COUNT", "2"), ("TEAM", "team-m")]),
        &BTreeMap::new(),
    )
    .unwrap();
    let info = &parts.entries[0].model_info;
    assert_eq!(info.get("id"), Some(&Json::Text("reserved-id".to_owned())));
    assert_eq!(
        info.get("ptu_count"),
        Some(&Json::Number(Number::from(2_i64)))
    );
    assert_eq!(
        info.get("cost_per_ptu_per_hour"),
        Some(&Json::Number(Number::from(3_u32)))
    );
    assert_eq!(
        info.get("ptu_effective_from"),
        Some(&Json::Text("2026-01-01T00:00:00Z".to_owned()))
    );
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
    assert_eq!(info.get("team_id"), Some(&Json::Text("team-m".to_owned())));
    assert_eq!(
        info.get("team_public_model_name"),
        Some(&Json::Text("public-reserved".to_owned()))
    );
}

#[rstest]
#[case::attribution_on(
    &[("PTU_COUNT", "2"), ("TEAM", "team-m"), (PTU_COST_ATTRIBUTION_ENV_VAR, "True")],
    true
)]
#[case::attribution_off(&[("PTU_COUNT", "2"), ("TEAM", "team-m")], false)]
fn a_resolved_reservation_serves_only_its_team(
    #[case] answers: &'static [(&'static str, &'static str)],
    #[case] zeroed: bool,
) {
    let parts = RouterParts::from_shared(
        &reserved_config(),
        false,
        &lookup_answering(answers),
        &BTreeMap::new(),
    )
    .unwrap();
    let router = ProxyRouter::build(parts).expect("the router builds");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(
        snapshot.models[0]
            .litellm_params
            .contains_key("input_cost_per_token"),
        zeroed
    );
    let selected = |model: &str, team: Option<&str>| {
        credential_deployment(&snapshot, model, team)
            .expect("the lookup reads the snapshot")
            .is_some()
    };
    assert!(selected("public-reserved", Some("team-m")));
    assert!(selected("reserved-internal", Some("team-m")));
    assert!(!selected("public-reserved", Some("team-a")));
    assert!(!selected("reserved-internal", Some("team-a")));
    assert!(!selected("reserved-internal", None));
}

#[test]
fn an_unresolved_reference_lays_null_over_the_entry_value() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("TEAM".to_owned(), "team-a".to_owned())]),
    }
    .load(RESERVED)
    .expect("the reserved config loads");
    let mut entries = vec![entry(
        "reserved-internal",
        params("openai/gpt-4o"),
        JsonObject::from_iter([("team_id".to_owned(), Json::Text("team-b".to_owned()))]),
    )];
    lay_deferred_info(&config, &SecretLookup::environment_only(), &mut entries).unwrap();
    let info = &entries[0].model_info;
    assert_eq!(info.get("team_id"), Some(&Json::Text("team-a".to_owned())));
    assert_eq!(info.get("ptu_count"), Some(&Json::Null));
    assert_eq!(
        info.get("team_public_model_name"),
        Some(&Json::Text("public-reserved".to_owned()))
    );
}

fn reservation() -> Vec<(&'static str, Json)> {
    vec![
        ("ptu_count", Json::Number(Number::from(5_u32))),
        ("cost_per_ptu_per_hour", Json::Number(Number::from(2_u32))),
        (
            "ptu_effective_from",
            Json::Text("2026-01-01T00:00:00Z".to_owned()),
        ),
        ("team_id", Json::Text("team-a".to_owned())),
    ]
}

#[rstest]
#[case::complete_reservation("{}", reservation(), "true", false)]
#[case::attribution_off("{}", reservation(), "false", true)]
#[case::declared_id("{id: own-id}", reservation(), "true", true)]
#[case::database_row(
    "{}",
    [reservation(), vec![("db_model", Json::Bool(true))]].concat(),
    "true",
    true
)]
#[case::config_row(
    "{}",
    [reservation(), vec![("db_model", Json::Bool(false))]].concat(),
    "true",
    false
)]
#[case::null_count("{}", [reservation(), vec![("ptu_count", Json::Null)]].concat(), "true", true)]
#[case::list_count(
    "{}",
    [reservation(), vec![("ptu_count", Json::List(Vec::new()))]].concat(),
    "true",
    true
)]
#[case::without_a_team("{}", reservation()[..3].to_vec(), "true", true)]
#[case::date_only(
    "{}",
    vec![("ptu_effective_from", Json::Text("2026-01-01T00:00:00Z".to_owned()))],
    "true",
    true
)]
#[case::no_ptu_fields("{}", vec![("team_id", Json::Text("team-a".to_owned()))], "true", true)]
fn only_a_generated_id_on_an_attributed_reservation_is_dropped(
    #[case] declared: &str,
    #[case] fields: Vec<(&str, Json)>,
    #[case] flag: &str,
    #[case] kept: bool,
) {
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: gpt-4o}}\n    model_info: {declared}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::from([(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), flag.to_owned())]),
    }
    .load(&source)
    .expect("the config loads");
    let mut parts = RouterParts::from_config(&config, false);
    parts.entries[0].model_info = JsonObject::from_iter(
        [("id", Json::Text("generated".to_owned()))]
            .into_iter()
            .chain(fields)
            .map(|(name, value)| (name.to_owned(), value)),
    );
    parts.drop_generated_ptu_ids(&config);
    assert_eq!(parts.entries[0].model_info.contains_key("id"), kept);
}

#[test]
fn invalid_resolved_counts_stop_router_construction() {
    let error = RouterParts::from_shared(
        &reserved_config(),
        false,
        &SecretLookup::environment_only(),
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("ptu_count"));
    assert!(!format!("{error:?}").contains("not-a-count"));
}
