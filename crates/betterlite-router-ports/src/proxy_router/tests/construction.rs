use std::collections::BTreeMap;
use std::fs::write;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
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
