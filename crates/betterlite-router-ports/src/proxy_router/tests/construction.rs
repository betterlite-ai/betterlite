use std::collections::BTreeMap;
use std::fs::write;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::deployment_construction::{
    LITELLM_ENVIRONMENT_ENV_VAR, RouterConstruction,
};
use betterlite_config::types::{Config, RouterSettings};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use serde_json::Number;

use super::capture_logs;
use crate::proxy_router::parts::RouterParts;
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

struct CountingManager {
    reads: Arc<Mutex<Vec<String>>>,
    answer: &'static str,
}

impl CustomSecretManager for CountingManager {
    fn secret_manager_name(&self) -> &'static str {
        "counting"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret_name.to_owned());
        if secret_name == PTU_COST_ATTRIBUTION_ENV_VAR {
            Ok(Some(SecretString::from(self.answer)))
        } else {
            Ok(None)
        }
    }
}

fn counting_lookup(answer: &'static str) -> (SecretLookup, Arc<Mutex<Vec<String>>>) {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let handle: Arc<dyn CustomSecretManager> = Arc::new(CountingManager {
        reads: Arc::clone(&reads),
        answer,
    });
    let mut lookup = SecretLookup::environment_only();
    lookup.manager = Arc::new(RwLock::new(Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(handle),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    }))));
    (lookup, reads)
}

fn config_from(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config loads")
}

fn environment_flag(value: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), value.to_owned())])
}

fn recorded_reads(reads: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    reads.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

const PTU_DEPLOYMENT: &str = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n";

#[test]
fn from_config_skips_the_ptu_flag_read_without_ptu_deployments() {
    let config = config_from(
        "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n",
    );
    let (lookup, reads) = counting_lookup("true");
    let parts = RouterParts::from_shared(&config, false, &lookup, &BTreeMap::new());
    assert!(!parts.construction.ptu_cost_attribution);
    assert!(recorded_reads(&reads).is_empty());
}

#[test]
fn from_config_reads_the_ptu_flag_once_for_a_ptu_deployment() {
    let config = config_from(PTU_DEPLOYMENT);
    let (lookup, reads) = counting_lookup("true");
    let parts = RouterParts::from_shared(&config, false, &lookup, &BTreeMap::new());
    assert!(parts.construction.ptu_cost_attribution);
    assert_eq!(
        recorded_reads(&reads),
        vec![PTU_COST_ATTRIBUTION_ENV_VAR.to_owned()]
    );
}

#[test]
fn from_shared_reads_the_effective_environment_flag() {
    let config = config_from(PTU_DEPLOYMENT);
    let lookup = SecretLookup::environment_only();
    let enabled = RouterParts::from_shared(&config, false, &lookup, &environment_flag("true"));
    assert!(enabled.construction.ptu_cost_attribution);
    let disabled = RouterParts::from_shared(&config, false, &lookup, &environment_flag("false"));
    assert!(!disabled.construction.ptu_cost_attribution);
}

#[test]
fn from_shared_uses_the_effective_environment_over_the_yaml_flag() {
    let yaml_false = config_from(&format!(
        "environment_variables:\n  {PTU_COST_ATTRIBUTION_ENV_VAR}: \"false\"\n{PTU_DEPLOYMENT}"
    ));
    let enabled = RouterParts::from_shared(
        &yaml_false,
        false,
        &SecretLookup::environment_only(),
        &environment_flag("true"),
    );
    assert!(enabled.construction.ptu_cost_attribution);
    let yaml_true = config_from(&format!(
        "environment_variables:\n  {PTU_COST_ATTRIBUTION_ENV_VAR}: \"true\"\n{PTU_DEPLOYMENT}"
    ));
    let disabled = RouterParts::from_shared(
        &yaml_true,
        false,
        &SecretLookup::environment_only(),
        &environment_flag("false"),
    );
    assert!(!disabled.construction.ptu_cost_attribution);
}

#[test]
fn from_shared_prefers_the_manager_over_the_effective_environment_flag() {
    let config = config_from(PTU_DEPLOYMENT);
    let (lookup, reads) = counting_lookup("false");
    let parts = RouterParts::from_shared(&config, false, &lookup, &environment_flag("true"));
    assert!(!parts.construction.ptu_cost_attribution);
    assert_eq!(
        recorded_reads(&reads),
        vec![PTU_COST_ATTRIBUTION_ENV_VAR.to_owned()]
    );
}

#[test]
fn from_config_entries_carry_the_ptu_fields_and_db_model() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n      db_model: false\n";
    let config = config_from(source);
    let parts = RouterParts::from_config(&config, false);
    let info = &parts.entries[0].model_info;
    let count: Number = "10".parse().expect("literal number");
    let rate: Number = "2.5".parse().expect("literal number");
    assert_eq!(info.get("ptu_count"), Some(&Json::Number(count)));
    assert_eq!(info.get("cost_per_ptu_per_hour"), Some(&Json::Number(rate)));
    assert_eq!(
        info.get("ptu_effective_from"),
        Some(&Json::Text("2026-01-01T00:00:00Z".to_owned()))
    );
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
}

#[test]
fn from_shared_resolves_environment_references_through_the_lookup() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT\n";
    let config = config_from(source);
    let environment = BTreeMap::from([("PTU_COUNT".to_owned(), "12".to_owned())]);
    let parts = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &environment,
    );
    let count: Number = "12".parse().expect("literal number");
    assert_eq!(
        parts.entries[0].model_info.get("ptu_count"),
        Some(&Json::Number(count))
    );
}

#[test]
fn from_shared_carries_the_configured_team_id_for_a_complete_reservation() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: ptu-id\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n";
    let config = config_from(source);
    let parts = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &environment_flag("true"),
    );
    assert!(parts.construction.ptu_cost_attribution);
    assert_eq!(
        parts.entries[0].model_info.get("team_id"),
        Some(&Json::Text("team-a".to_owned()))
    );
    let router = ProxyRouter::build(parts).expect("the complete reservation registers");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "ptu-deployment");
}

#[test]
fn from_config_skips_an_incomplete_ptu_deployment_with_attribution_enabled() {
    let config = config_from(PTU_DEPLOYMENT);
    let parts = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &environment_flag("true"),
    );
    assert!(parts.construction.ptu_cost_attribution);
    let router =
        ProxyRouter::build(parts).expect("the router builds while skipping the deployment");
    assert!(router.catalog_snapshot().models.is_empty());
}

#[test]
fn from_shared_skips_out_of_bounds_ptu_fields_when_attribution_is_disabled() {
    let source = "model_list:\n  - model_name: too-many\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: too-many\n      team_id: team-a\n      ptu_count: 1000001\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n  - model_name: costly\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: costly\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 1000001\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n  - model_name: negative\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: negative\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: -1\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n  - model_name: boundary\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: boundary\n      team_id: team-a\n      ptu_count: 1000000\n      cost_per_ptu_per_hour: 1000000\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n";
    let config = config_from(source);
    let parts = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &BTreeMap::new(),
    );
    assert!(!parts.construction.ptu_cost_attribution);
    assert_eq!(parts.entries.len(), 4);
    assert_eq!(parts.entries[3].model_name, "boundary");
    let router = ProxyRouter::build(parts).expect("the router builds with the valid deployment");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "boundary");
    assert_eq!(snapshot.model_names.len(), 4);
}

#[test]
fn from_shared_skips_inverted_ptu_windows_when_attribution_is_disabled() {
    let source = "model_list:\n  - model_name: inverted\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: inverted\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-06-01T00:00:00Z\"\n      ptu_effective_to: \"2026-01-01T00:00:00Z\"\n  - model_name: empty-window\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: empty-window\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n      ptu_effective_to: \"2026-01-01T00:00:00Z\"\n  - model_name: ordered\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: ordered\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n      ptu_effective_to: \"2026-01-01T00:00:01Z\"\n";
    let config = config_from(source);
    let parts = RouterParts::from_shared(
        &config,
        false,
        &SecretLookup::environment_only(),
        &BTreeMap::new(),
    );
    assert_eq!(parts.entries.len(), 3);
    assert_eq!(parts.entries[2].model_name, "ordered");
    let router = ProxyRouter::build(parts).expect("the router builds with the valid deployment");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "ordered");
    assert_eq!(snapshot.model_names.len(), 3);
}

#[test]
fn from_config_skips_the_ptu_flag_read_for_database_models_and_null_fields() {
    let database = config_from(
        "model_list:\n  - model_name: db\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      db_model: true\n      ptu_count: 10\n",
    );
    let (lookup, reads) = counting_lookup("true");
    let parts = RouterParts::from_shared(&database, false, &lookup, &BTreeMap::new());
    assert!(!parts.construction.ptu_cost_attribution);
    assert!(recorded_reads(&reads).is_empty());
    let nulls = config_from(
        "model_list:\n  - model_name: nulls\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: null\n      ptu_effective_to: null\n",
    );
    let (null_lookup, null_reads) = counting_lookup("true");
    let null_parts = RouterParts::from_shared(&nulls, false, &null_lookup, &BTreeMap::new());
    assert!(!null_parts.construction.ptu_cost_attribution);
    assert!(recorded_reads(&null_reads).is_empty());
}

#[test]
fn from_resolved_strips_implicit_ids_and_drops_out_of_bounds_deployments() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT\n  - model_name: invalid\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 1000001\n  - model_name: explicit\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: explicit-id\n";
    let config = config_from(source);
    let mut implicit_info = JsonObject::new();
    implicit_info.insert("id".to_owned(), Json::Text("implicit-id".to_owned()));
    implicit_info.insert(
        "ptu_count".to_owned(),
        Json::Number("10".parse().expect("literal number")),
    );
    let mut explicit_info = JsonObject::new();
    explicit_info.insert("id".to_owned(), Json::Text("explicit-id".to_owned()));
    let entries = vec![
        entry("ptu", params("openai/gpt-4o"), implicit_info),
        entry("invalid", params("openai/gpt-4o"), JsonObject::new()),
        entry("explicit", params("openai/gpt-4o"), explicit_info),
        entry("extra", params("openai/gpt-4o"), JsonObject::new()),
    ];
    let environment = BTreeMap::from([
        ("PTU_COUNT".to_owned(), "10".to_owned()),
        (PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), "true".to_owned()),
        (
            LITELLM_ENVIRONMENT_ENV_VAR.to_owned(),
            "production".to_owned(),
        ),
    ]);
    let lookup = SecretLookup::environment_only();
    let parts = RouterParts::from_resolved(&config, false, &lookup, entries, &environment);
    assert!(parts.construction.ptu_cost_attribution);
    assert_eq!(
        parts.construction.environment.as_deref(),
        Some("production")
    );
    assert_eq!(parts.entries.len(), 4);
    assert_eq!(parts.entries[0].model_name, "ptu");
    assert!(!parts.entries[0].model_info.contains_key("id"));
    assert_eq!(parts.entries[1].model_name, "invalid");
    assert_eq!(
        parts.entries[1].model_info.get("id"),
        Some(&Json::Bool(true))
    );
    assert_eq!(parts.entries[2].model_name, "explicit");
    assert_eq!(
        parts.entries[2].model_info.get("id"),
        Some(&Json::Text("explicit-id".to_owned()))
    );
    assert_eq!(parts.entries[3].model_name, "extra");
}

#[test]
fn from_resolved_keeps_implicit_ids_unless_attribution_applies_to_ptu_deployment() {
    let config = config_from(
        "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n",
    );
    let lookup = SecretLookup::environment_only();
    let enabled_entries = vec![
        entry(
            "plain",
            params("openai/gpt-4o"),
            JsonObject::from_iter([("id".to_owned(), Json::Text("plain-implicit".to_owned()))]),
        ),
        entry(
            "ptu",
            params("openai/gpt-4o"),
            JsonObject::from_iter([
                ("id".to_owned(), Json::Text("ptu-implicit".to_owned())),
                ("ptu_count".to_owned(), Json::Number(Number::from(10_u32))),
            ]),
        ),
    ];
    let enabled = RouterParts::from_resolved(
        &config,
        false,
        &lookup,
        enabled_entries,
        &environment_flag("true"),
    );
    assert!(enabled.construction.ptu_cost_attribution);
    assert_eq!(
        enabled.entries[0].model_info.get("id"),
        Some(&Json::Text("plain-implicit".to_owned()))
    );
    assert!(!enabled.entries[1].model_info.contains_key("id"));
    let disabled_entries = vec![
        entry(
            "plain",
            params("openai/gpt-4o"),
            JsonObject::from_iter([("id".to_owned(), Json::Text("plain-implicit".to_owned()))]),
        ),
        entry(
            "ptu",
            params("openai/gpt-4o"),
            JsonObject::from_iter([
                ("id".to_owned(), Json::Text("ptu-implicit".to_owned())),
                ("ptu_count".to_owned(), Json::Number(Number::from(10_u32))),
            ]),
        ),
    ];
    let disabled =
        RouterParts::from_resolved(&config, false, &lookup, disabled_entries, &BTreeMap::new());
    assert!(!disabled.construction.ptu_cost_attribution);
    assert_eq!(
        disabled.entries[0].model_info.get("id"),
        Some(&Json::Text("plain-implicit".to_owned()))
    );
    assert_eq!(
        disabled.entries[1].model_info.get("id"),
        Some(&Json::Text("ptu-implicit".to_owned()))
    );
}
