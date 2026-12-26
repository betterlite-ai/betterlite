use std::collections::BTreeMap;
use std::fs::write;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ProviderIdentity, ResolutionRequest, resolve};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::capture_logs;
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

pub(super) const CUSTOM_INPUT_COST: f64 = 0.001;

const CORTECS: &str = "https://api.cortecs.ai/v1";

const VLLM_BASE: &str = "https://vllm.example/v1";

pub(super) fn parts(
    entries: Vec<ModelEntry>,
    environment: Option<&str>,
    timezones: TimeZoneDatabase,
) -> RouterParts {
    RouterParts {
        entries,
        generated_ids: Vec::new(),
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        environment: BTreeMap::new(),
        construction: RouterConstruction {
            environment: environment.map(str::to_owned),
            ptu_cost_attribution: false,
            variables: BTreeMap::new(),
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

pub(super) fn plain(model_name: &str, model: &str) -> ModelEntry {
    entry(model_name, params(model), JsonObject::new())
}

fn build(entries: Vec<ModelEntry>) -> ProxyRouter {
    ProxyRouter::build(parts(entries, None, TimeZoneDatabase::from_env()))
        .expect("the router builds")
}

pub(super) fn object<'map>(fields: &'map JsonObject, key: &str) -> &'map JsonObject {
    match fields.get(key) {
        Some(Json::Object(entry)) => entry,
        other => panic!("expected an object under {key}, got {other:?}"),
    }
}

pub(super) fn number(entry: &JsonObject, field: &str) -> Option<f64> {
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

// A gpt-4o deployment with its own input price, registered under its own id.
pub(super) fn priced_deployment() -> ModelEntry {
    let mut litellm_params = params("gpt-4o");
    litellm_params.insert(
        "input_cost_per_token".to_owned(),
        Json::Number(Number::from_f64(CUSTOM_INPUT_COST).expect("the price is a number")),
    );
    let model_info =
        JsonObject::from_iter([("id".to_owned(), Json::Text("deploy-price".to_owned()))]);
    entry("price-chat", litellm_params, model_info)
}

#[test]
fn deployment_pricing_registered_by_id() {
    let router = build(vec![priced_deployment()]);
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
    assert!(
        router
            .cost_map_snapshot()
            .entries
            .contains_key("deploy-price")
    );
    assert!(router.cost_map_snapshot().entries.contains_key("gpt-4o"));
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
    assert!(router.cost_map_snapshot().entries.contains_key("gpt-4o"));
    assert!(router.cost_map_snapshot().entries.contains_key(identifier));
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
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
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
fn cost_map_refresh_answers_a_new_registry_key() {
    let router = build(vec![plain("mapped-chat", "gpt-4o")]);
    let before = router.cost_map_snapshot();
    let mut registry = router.registry.lock().unwrap();
    let probe = JsonObject::from_iter([(
        "litellm_provider".to_owned(),
        Json::Text("openai".to_owned()),
    )]);
    registry
        .model_cost
        .insert("refresh-probe".to_owned(), Json::Object(probe));
    assert!(
        !router
            .cost_map_snapshot()
            .entries
            .contains_key("refresh-probe")
    );
    router
        .refresh_cost_map(&registry)
        .expect("the registry's map parses");
    drop(registry);
    let after = router.cost_map_snapshot();
    assert!(after.entries.contains_key("refresh-probe"));
    assert!(after.entries.contains_key("gpt-4o"));
    assert!(!before.entries.contains_key("refresh-probe"));
    assert!(before.entries.contains_key("gpt-4o"));
}

// An unprefixed model on a JSON provider's base takes that provider, so the router keeps the deployment LiteLLM keeps.
#[test]
fn json_endpoint_deployment_stays_in_the_catalog() {
    let mut litellm_params = params("some-model");
    litellm_params.insert("api_base".to_owned(), Json::Text(CORTECS.to_owned()));
    let router = build(vec![entry(
        "cortecs-chat",
        litellm_params,
        JsonObject::new(),
    )]);
    let snapshot = router.catalog_snapshot();
    assert!(snapshot.provider_unresolved.is_empty());
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "cortecs-chat");
    let loaded = router.lookup.model_cost.load();
    let resolved = resolve(
        &ResolutionRequest {
            model: "some-model",
            custom_llm_provider: None,
            api_base: Some(CORTECS),
            api_key: None,
        },
        &router.lookup.resolution(&loaded),
    )
    .expect("the cortecs base names its provider");
    assert_eq!(
        resolved.provider,
        ProviderIdentity::Known(ProviderId::Cortecs)
    );
}

fn hosted_vllm_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HOSTED_VLLM_API_BASE".to_owned(), VLLM_BASE.to_owned()),
        ("HOSTED_VLLM_API_KEY".to_owned(), "vllm-env-key".to_owned()),
    ])
}

// The api_base and api_key the router's lookup gives hosted_vllm/qwen, as the model info refresh reads them.
fn hosted_vllm_defaults(router: &ProxyRouter) -> (Option<String>, Option<String>) {
    let loaded = router.lookup.model_cost.load();
    let resolved = resolve(
        &ResolutionRequest {
            model: "hosted_vllm/qwen",
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        },
        &router.lookup.resolution(&loaded),
    )
    .expect("hosted_vllm resolves");
    let api_key = resolved
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    (resolved.api_base, api_key)
}

// get_secret reads HOSTED_VLLM_API_BASE and HOSTED_VLLM_API_KEY, so the router's lookup reads them from the parts.
#[test]
fn router_environment_gives_hosted_vllm_its_base_and_key() {
    let mut router_parts = parts(Vec::new(), None, TimeZoneDatabase::from_env());
    router_parts.environment = hosted_vllm_environment();
    let router = ProxyRouter::build(router_parts).expect("the router builds");
    assert_eq!(
        hosted_vllm_defaults(&router),
        (Some(VLLM_BASE.to_owned()), Some("vllm-env-key".to_owned()))
    );
    assert_eq!(
        hosted_vllm_defaults(&build(Vec::new())),
        (None, Some("fake-api-key".to_owned()))
    );
}

// from_config takes the map RouterConstruction::read was given, as the startup builder hands it.
#[test]
fn router_environment_from_config_is_the_read_map() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("the config loads");
    let environment = hosted_vllm_environment();
    let construction = RouterConstruction::read(&SecretLookup::environment_only(), &environment);
    let router_parts = RouterParts::from_config(&config, false, construction);
    assert_eq!(router_parts.environment, environment);
    let described = format!("{:?}", router_parts.construction);
    assert!(described.starts_with("RouterConstruction {"));
    assert!(!described.contains("vllm-env-key"));
    let router = ProxyRouter::build(router_parts).expect("the router builds");
    assert_eq!(
        hosted_vllm_defaults(&router),
        (Some(VLLM_BASE.to_owned()), Some("vllm-env-key".to_owned()))
    );
}
