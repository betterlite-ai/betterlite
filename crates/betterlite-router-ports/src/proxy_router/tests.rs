#![cfg(test)]

mod construction;
mod follow;
mod indexes;
mod model_info;

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::io;
use std::str::from_utf8;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::{Config, RouterSettings};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::scalars::IntOrText;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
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
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};
use uuid::Uuid;

use super::error::ProxyRouterError;
use super::parts::{RouterParts, model_entry};
use super::router::ProxyRouter;

const OPENAI_KEY: &str = "OPENAI_KEY";

pub(crate) const TEAM_PUBLIC: &str = "team-special";

pub(crate) const TEAM_WILDCARD: &str = "team-wild-*";

const CONFIG: &str = r#"
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_KEY
  - model_name: chat
    litellm_params:
      model: azure/gpt-4o
      api_base: https://azure.example/v1
      api_version: "2024-02-01"
      ssl_verify: false
  - model_name: "wild-*"
    litellm_params:
      model: anthropic/claude-3-5-sonnet-20240620
  - model_name: broken
    litellm_params:
      api_base: https://broken.example
router_settings:
  routing_strategy: simple-shuffle
  num_retries: 2
  model_group_alias:
    chat-alias: chat
    hidden-alias:
      model: chat
      hidden: true
  routing_groups:
    - group_name: cheap
      models:
        - chat
      routing_strategy: simple-shuffle
"#;

// A provider neither LiteLLM nor betterlite knows, which no typed config field can reject at load.
const UNKNOWN_PROVIDER_CONFIG: &str = "
model_list:
  - model_name: mystery
    litellm_params:
      model: no-such-provider/mystery
";

// LiteLLM starts a local ollama server for this shape of entry; betterlite keeps it as a deployment.
const OLLAMA_CONFIG: &str = "
model_list:
  - model_name: local-llama
    litellm_params:
      model: ollama/llama3
";

// A config entry that declares its own deployment id instead of letting set_model_list generate one.
const DECLARED_ID_CONFIG: &str = "
model_list:
  - model_name: declared
    litellm_params:
      model: openai/gpt-4o
    model_info:
      id: my-declared-id
";

// The numeric litellm_params keys a config entry can set, each one a different number type.
const NUMBER_PARAMS_CONFIG: &str = "
model_list:
  - model_name: tuned
    litellm_params:
      model: openai/gpt-4o
      timeout: 30.5
      stream_timeout: 12.0
      max_retries: 3
      rpm: 600
      tpm: 9000
      weight: 2
";

// The fixture config as the production loader reads it, with the one environment entry its api_key names.
pub(crate) fn load_config() -> Config {
    let environment = BTreeMap::from([(OPENAI_KEY.to_owned(), "sk-test".to_owned())]);
    ConfigLoader {
        lookup: environment,
    }
    .load(CONFIG)
    .expect("the fixture config loads")
}

pub(crate) fn router_from_config(config: &Config, cache_enabled: bool) -> ProxyRouter {
    let parts = RouterParts::from_config(config, cache_enabled, RouterConstruction::default());
    ProxyRouter::build(parts).expect("the fixture router builds")
}

// Answers the PTU flag and nothing else, as a configured custom secret manager does.
struct FlagManager(&'static str);

impl CustomSecretManager for FlagManager {
    fn secret_manager_name(&self) -> &'static str {
        "test"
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
        if secret_name == PTU_COST_ATTRIBUTION_ENV_VAR {
            Ok(Some(SecretString::from(self.0)))
        } else {
            Ok(None)
        }
    }
}

fn lookup_answering_flag(answer: &'static str) -> SecretLookup {
    let handle: Arc<dyn CustomSecretManager> = Arc::new(FlagManager(answer));
    let mut lookup = SecretLookup::environment_only();
    lookup.manager = Arc::new(RwLock::new(Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(handle),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }))));
    lookup
}

// Team deployments as the database rows carry them: config.yaml cannot name team fields yet.
pub(crate) fn install_team_deployments(router: &ProxyRouter) {
    let snapshot = router.catalog_snapshot();
    let mut catalog = (*snapshot).clone();
    for spec in [team_deployment(TEAM_PUBLIC), team_deployment(TEAM_WILDCARD)] {
        catalog
            .index_patterns(&spec)
            .expect("the team deployment indexes");
        catalog.push(spec);
    }
    let mut held = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    *held = Arc::new(catalog);
    drop(held);
}

fn team_deployment(public_name: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let mut info = JsonObject::new();
    info.insert("team_id".to_owned(), Json::Text("team-a".to_owned()));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text(public_name.to_owned()),
    );
    DeploymentSpec::new(
        "team-deployment".to_owned(),
        params,
        info,
        JsonObject::new(),
        || Uuid::new_v4().to_string(),
    )
    .expect("the team deployment builds")
}

fn search_tool(name: &str) -> SearchToolEntry {
    SearchToolEntry {
        search_tool_id: Some(format!("{name}-id")),
        search_tool_name: Some(name.to_owned()),
        litellm_params: SearchToolParams {
            search_provider: Some("tavily".to_owned()),
            api_key: None,
            api_base: None,
            extra: IndexMap::new(),
        },
        search_tool_info: None,
    }
}

#[test]
fn build_lists_every_valid_deployment_and_skips_the_invalid_one() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    let names: Vec<&str> = snapshot
        .models
        .iter()
        .map(|spec| spec.model_name.as_str())
        .collect();
    assert_eq!(names, vec!["chat", "chat", "wild-*"]);
    assert_eq!(snapshot.name_index.get("chat").map(Vec::len), Some(2));
    assert_eq!(snapshot.id_index.len(), 3);
    assert_eq!(
        snapshot.models[0].litellm_params.get("model"),
        Some(&Json::Text("openai/gpt-4o".to_owned()))
    );
    let entry = model_entry(&config.model_list[0]);
    assert_eq!(
        snapshot.models[0].id(),
        Some(generate_model_id(&entry.model_name, &entry.litellm_params).as_str())
    );
    assert_eq!(
        snapshot.models[0].litellm_params.get("api_key"),
        Some(&Json::Text("sk-test".to_owned()))
    );
    assert_eq!(
        snapshot.models[1].litellm_params.get("api_base"),
        Some(&Json::Text("https://azure.example/v1".to_owned()))
    );
    assert_eq!(
        snapshot.models[1].litellm_params.get("api_version"),
        Some(&Json::Text("2024-02-01".to_owned()))
    );
    assert_eq!(
        snapshot.models[1].litellm_params.get("ssl_verify"),
        Some(&Json::Bool(false))
    );
    assert!(!snapshot.name_index.contains_key("broken"));
    // the set deduplicates the two chat entries, and the skipped entry's name still lists
    assert_eq!(snapshot.model_names.len(), 3);
    assert!(snapshot.model_names.contains("chat"));
    assert!(snapshot.model_names.contains("broken"));
}

#[test]
fn build_skips_a_deployment_of_an_unknown_provider() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(UNKNOWN_PROVIDER_CONFIG)
    .expect("the unknown provider config loads");
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 0);
    assert_eq!(
        snapshot
            .provider_unresolved
            .iter()
            .map(|input| input.model_name.as_str())
            .collect::<Vec<_>>(),
        vec!["mystery"]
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

// LiteLLM expands an organization list into one deployment per organization; the typed config refuses the key.
const ORGANIZATION_CONFIG: &str = "
model_list:
  - model_name: org-chat
    litellm_params:
      model: openai/gpt-4o
      organization:
        - org-a
        - org-b
";

#[test]
fn build_refuses_a_litellm_params_organization_list() {
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(ORGANIZATION_CONFIG)
    .expect_err("the typed config has no organization key");
    assert!(
        error
            .to_string()
            .contains("model_list.0.litellm_params.organization")
    );
}

#[test]
fn build_keeps_an_ollama_deployment_without_an_api_base() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(OLLAMA_CONFIG)
    .expect("the ollama config loads");
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "local-llama");
    assert_eq!(
        snapshot.models[0].litellm_params.get("model"),
        Some(&Json::Text("ollama/llama3".to_owned()))
    );
}

#[test]
fn build_keeps_a_declared_model_info_id() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(DECLARED_ID_CONFIG)
    .expect("the declared id config loads");
    let entry = model_entry(&config.model_list[0]);
    assert_eq!(
        entry.model_info.get("id"),
        Some(&Json::Text("my-declared-id".to_owned()))
    );
    let router = router_from_config(&config, false);
    assert_eq!(
        router.catalog_snapshot().models[0].id(),
        Some("my-declared-id")
    );
}

#[tokio::test]
async fn the_config_router_reads_the_ptu_flag_through_the_lookup() {
    let config = load_config();
    let environment = BTreeMap::new();
    let secrets = lookup_answering_flag("true");
    let construction = RouterConstruction::read(&secrets, &environment).await;
    let parts = RouterParts::from_config(&config, false, construction);
    assert!(parts.construction.ptu_cost_attribution);
    *secrets.manager.write().unwrap() = None;
    let reloaded = RouterConstruction::read(&secrets, &environment).await;
    let emptied = RouterParts::from_config(&config, false, reloaded);
    assert!(!emptied.construction.ptu_cost_attribution);
    let environment_only = RouterParts::from_config(
        &config,
        false,
        RouterConstruction::read(&SecretLookup::environment_only(), &environment).await,
    );
    assert!(!environment_only.construction.ptu_cost_attribution);
}

#[test]
fn build_keeps_each_deployments_keepalive_interval() {
    let router = router_of(
        "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
  - model_name: chat
    litellm_params: {model: openai/gpt-4o-mini, keepalive_seconds: 0}
  - model_name: chat
    litellm_params: {model: openai/gpt-4.1, keepalive_seconds: 1.5}
  - model_name: other
    litellm_params: {model: openai/gpt-4o, keepalive_seconds: '2'}
litellm_settings:
  sse_keepalive_ping_interval_seconds: 7",
    );
    let snapshot = router.catalog_snapshot();
    let key = "keepalive_seconds";
    assert_eq!(snapshot.models.len(), 4);
    assert!(!snapshot.models[0].litellm_params.contains_key(key));
    assert_eq!(
        numeric_param(&snapshot.models[1].litellm_params, key),
        Some(0.0_f64)
    );
    assert_eq!(
        numeric_param(&snapshot.models[2].litellm_params, key),
        Some(1.5_f64)
    );
    assert_eq!(
        snapshot.models[3].litellm_params.get(key),
        Some(&Json::Text("2".to_owned()))
    );
}

#[test]
fn build_keeps_every_numeric_litellm_param() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(NUMBER_PARAMS_CONFIG)
    .expect("the numeric params config loads");
    let entry = model_entry(&config.model_list[0]);
    assert_eq!(
        numeric_param(&entry.litellm_params, "timeout"),
        Some(30.5_f64)
    );
    assert_eq!(
        numeric_param(&entry.litellm_params, "stream_timeout"),
        Some(12.0_f64)
    );
    assert_eq!(
        numeric_param(&entry.litellm_params, "max_retries"),
        Some(3.0_f64)
    );
    assert_eq!(numeric_param(&entry.litellm_params, "rpm"), Some(600.0_f64));
    assert_eq!(
        numeric_param(&entry.litellm_params, "tpm"),
        Some(9_000.0_f64)
    );
    assert_eq!(
        numeric_param(&entry.litellm_params, "weight"),
        Some(2.0_f64)
    );
}

// A litellm_params number as f64, for the keys model_entry writes as JSON numbers.
fn numeric_param(params: &JsonObject, key: &str) -> Option<f64> {
    match params.get(key) {
        Some(Json::Number(number)) => number.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// The untyped litellm_params keys the typed config cannot carry: they reach the catalog only through ModelEntry.
#[test]
fn build_keeps_untyped_litellm_params() {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text("bedrock/mystery".to_owned()));
    params.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("bedrock".to_owned()),
    );
    params.insert(
        "aws_region_name".to_owned(),
        Json::Text("us-east-1".to_owned()),
    );
    let router = ProxyRouter::build(RouterParts {
        entries: vec![ModelEntry {
            model_name: "claude".to_owned(),
            litellm_params: params,
            model_info: JsonObject::new(),
            extra: JsonObject::new(),
        }],
        generated_ids: Vec::new(),
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        environment: BTreeMap::new(),
        construction: RouterConstruction::default(),
        timezones: TimeZoneDatabase::from_env(),
    })
    .expect("the router builds");
    let snapshot = router.catalog_snapshot();
    let deployment = snapshot.models.first().expect("the entry is a deployment");
    assert_eq!(
        deployment.litellm_params.get("custom_llm_provider"),
        Some(&Json::Text("bedrock".to_owned()))
    );
    assert_eq!(
        deployment.litellm_params.get("aws_region_name"),
        Some(&Json::Text("us-east-1".to_owned()))
    );
}

#[test]
fn build_describes_itself_with_the_settings_only() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let described = format!("{router:?}");
    assert!(described.starts_with("ProxyRouter {"));
    assert!(described.contains("settings"));
    assert!(described.ends_with(".. }"));
}

// The entries hold the resolved api_key as plain JSON, so RouterParts' Debug must print the model names and no key.
#[test]
fn parts_debug_never_prints_an_api_key() {
    let config = load_config();
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    assert_eq!(
        parts.entries[0].litellm_params.get("api_key"),
        Some(&Json::Text("sk-test".to_owned()))
    );
    let described = format!("{parts:?}");
    assert!(described.starts_with("RouterParts {"));
    assert!(described.contains("chat"));
    assert!(!described.contains("sk-test"));
    assert!(!described.contains("api_key"));
}

#[test]
fn build_indexes_wildcards_aliases_and_routing_groups() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    assert_eq!(
        snapshot
            .pattern_router
            .route("wild-gpt", None)
            .map(|rows| rows.len()),
        Some(1)
    );
    assert!(snapshot.pattern_router.route("plain-gpt", None).is_none());
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    assert!(queries.is_recognized_model("chat"));
    assert!(queries.is_recognized_model("chat-alias"));
    assert!(queries.is_recognized_model("cheap"));
    assert!(!queries.is_recognized_model("unknown-model"));
    assert_eq!(
        queries
            .lookup
            .get_model_list(Some("chat-alias"), None)
            .expect("the alias rows read")
            .len(),
        2
    );
    assert_eq!(router.model_group_aliases().len(), 2);
    assert!(indexes.routing_groups.callable_group("cheap").is_some());
}

// routing_groups: an empty group_name refuses startup, as parse_routing_groups does.
const EMPTY_GROUP_NAME_CONFIG: &str = r#"
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  routing_groups:
    - group_name: ""
      models:
        - chat
      routing_strategy: simple-shuffle
"#;

// routing_groups: "default" names the implicit fallback group, so parse_routing_groups refuses it.
const RESERVED_GROUP_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  routing_groups:
    - group_name: default
      models:
        - chat
      routing_strategy: simple-shuffle
";

// routing_groups: two non-priority groups claiming one model refuse startup.
const SHARED_MODEL_GROUPS_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  routing_groups:
    - group_name: first
      models:
        - chat
      routing_strategy: simple-shuffle
    - group_name: second
      models:
        - chat
      routing_strategy: simple-shuffle
";

// routing_groups: a member missing from model_list still builds, with parse_routing_groups' warning.
const UNKNOWN_MEMBER_GROUP_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  routing_groups:
    - group_name: ghost-group
      models:
        - ghost
      routing_strategy: simple-shuffle
";

// A group named after the entry set_model_list skipped: LiteLLM's known names hold only created deployments.
const SKIPPED_NAME_GROUP_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
  - model_name: broken
    litellm_params:
      api_base: https://broken.example
router_settings:
  routing_groups:
    - group_name: broken
      models:
        - chat
      routing_strategy: simple-shuffle
";

// A group named after a created deployment: its name is shadowed, so only its members use its strategy.
const SHADOWED_GROUP_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  routing_groups:
    - group_name: chat
      models:
        - chat
      routing_strategy: simple-shuffle
";

// A priority group may not take a created deployment's name, where a strategy group only warns.
const SHADOWED_PRIORITY_GROUP_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
router_settings:
  routing_groups:
    - group_name: chat
      models:
        - chat
      routing_strategy: priority
      model_priorities:
        chat: 1
";

// The priority form of a skipped entry's name, which must not refuse startup as shadowed.
const SKIPPED_PRIORITY_GROUP_CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
  - model_name: broken
    litellm_params:
      api_base: https://broken.example
router_settings:
  routing_groups:
    - group_name: broken
      models:
        - chat
      routing_strategy: priority
      model_priorities:
        chat: 1
";

// The config text loaded with no environment entries and built.
fn router_of(config_text: &str) -> ProxyRouter {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(config_text)
    .expect("the config loads");
    router_from_config(&config, false)
}

// The routing group error a config text stops the build with.
fn routing_group_refusal(config_text: &str) -> RoutingGroupError {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(config_text)
    .expect("the config loads");
    match ProxyRouter::build(RouterParts::from_config(
        &config,
        false,
        RouterConstruction::default(),
    )) {
        Err(ProxyRouterError::RoutingGroups(error)) => error,
        Err(other) => panic!("the router failed for another reason: {other}"),
        Ok(_) => panic!("the router built despite the invalid routing groups"),
    }
}

#[test]
fn build_refuses_an_empty_routing_group_name() {
    let error = routing_group_refusal(EMPTY_GROUP_NAME_CONFIG);
    assert!(matches!(error, RoutingGroupError::EmptyName));
}

#[test]
fn build_refuses_the_reserved_default_group_name() {
    let error = routing_group_refusal(RESERVED_GROUP_CONFIG);
    assert!(matches!(error, RoutingGroupError::ReservedDefault));
}

#[test]
fn build_refuses_a_model_claimed_by_two_non_priority_groups() {
    let error = routing_group_refusal(SHARED_MODEL_GROUPS_CONFIG);
    assert!(matches!(
        error,
        RoutingGroupError::ModelOwnerConflict { .. }
    ));
}

#[test]
fn build_warns_about_a_group_member_missing_from_model_list() {
    let (logs, _guard) = capture_logs();
    let router = router_of(UNKNOWN_MEMBER_GROUP_CONFIG);
    let contents = logs.contents();
    assert!(contents.contains(
        "routing_groups: model_name 'ghost' (group 'ghost-group') is not in model_list; the group entry will only take effect once a deployment with that model_name is added."
    ));
    assert!(
        router
            .indexes_snapshot()
            .routing_groups
            .callable_group("ghost-group")
            .is_some()
    );
}

#[test]
fn build_lets_a_group_named_after_a_skipped_entry_be_callable() {
    let router = router_of(SKIPPED_NAME_GROUP_CONFIG);
    assert!(
        router
            .indexes_snapshot()
            .routing_groups
            .callable_group("broken")
            .is_some()
    );
}

#[test]
fn build_starts_a_priority_group_named_after_a_skipped_entry() {
    let router = router_of(SKIPPED_PRIORITY_GROUP_CONFIG);
    assert!(
        router
            .indexes_snapshot()
            .routing_groups
            .is_priority_group("broken")
    );
}

#[test]
fn build_warns_when_a_group_name_is_shadowed_by_a_deployment() {
    let (logs, _guard) = capture_logs();
    let router = router_of(SHADOWED_GROUP_CONFIG);
    let contents = logs.contents();
    assert!(contents.contains(
        "routing_groups: group_name 'chat' is shadowed by an existing model_name or model_group_alias; the group's strategy still applies to its members, but the name is not callable until renamed."
    ));
    assert!(
        router
            .indexes_snapshot()
            .routing_groups
            .callable_group("chat")
            .is_none()
    );
}

#[test]
fn build_refuses_a_priority_group_named_after_a_deployment() {
    let error = routing_group_refusal(SHADOWED_PRIORITY_GROUP_CONFIG);
    assert!(matches!(error, RoutingGroupError::PriorityShadow));
}

#[test]
fn build_keeps_the_router_settings_and_the_shared_search_tool_list() {
    let config = load_config();
    let mut parts = RouterParts::from_config(&config, true, RouterConstruction::default());
    assert!(parts.cache_responses);
    assert_eq!(parts.entries.len(), 4);
    assert_eq!(parts.settings.num_retries, Some(2));
    assert_eq!(parts.model_group_alias.len(), 2);
    assert_eq!(
        parts
            .routing_groups
            .as_ref()
            .map(|groups| groups.groups.len()),
        Some(1)
    );
    assert!(parts.search_tools.is_empty());
    parts.search_tools.push(search_tool("web"));
    let router = ProxyRouter::build(parts).expect("the fixture router builds");
    assert_eq!(router.settings.num_retries, Some(2));
    let first = Arc::clone(&router.search_tools);
    let second = Arc::clone(&router.search_tools);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.tool_names(), vec![Some("web".to_owned())]);
    assert!(router.cache_responses.load(Ordering::SeqCst));
}

#[test]
fn build_logs_the_initialized_models_and_the_skipped_deployment() {
    let (logs, _guard) = capture_logs();
    let config = load_config();
    let router = router_from_config(&config, false);
    let contents = logs.contents();
    assert!(contents.contains("LiteLLM: Proxy initialized with Config, Set models:"));
    assert!(contents.contains("    chat"));
    assert!(contents.contains("    broken"));
    assert!(contents.contains(
        "Error creating deployment: litellm_params.model is missing or not a string, ignoring and continuing with other deployments."
    ));
    assert_eq!(router.catalog_snapshot().models.len(), 3);
}

#[test]
fn build_indexes_a_team_deployments_public_model_name() {
    let config = load_config();
    let router = router_from_config(&config, false);
    install_team_deployments(&router);
    let snapshot = router.catalog_snapshot();
    let public = snapshot.team_public_model_names();
    assert!(public.contains(TEAM_PUBLIC));
    assert!(public.contains(TEAM_WILDCARD));
    assert!(!public.contains("wild-"));
}

#[test]
fn flags_cache_responses_start_from_the_config_and_flip_on() {
    let config = load_config();
    let router = router_from_config(&config, false);
    assert!(!router.cache_responses.load(Ordering::SeqCst));
    router.enable_cache_responses();
    assert!(router.cache_responses.load(Ordering::SeqCst));
    let cached = router_from_config(&config, true);
    assert!(cached.cache_responses.load(Ordering::SeqCst));
    cached.enable_cache_responses();
    assert!(cached.cache_responses.load(Ordering::SeqCst));
}

#[tokio::test]
async fn flags_attach_redis_keeps_the_first_client() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let first = Arc::new(unreachable_cache().await);
    let second = Arc::new(unreachable_cache().await);
    assert!(router.attach_redis(Arc::clone(&first)));
    assert!(!router.attach_redis(Arc::clone(&second)));
    let attached = router
        .redis_cache()
        .expect("the first client stays attached");
    assert!(Arc::ptr_eq(&attached, &first));
}

// A cache that opens without a server, so attaching it never waits on one.
async fn unreachable_cache() -> RedisCache {
    let mut overrides: RedisOverrides =
        serde_json::from_str("{}").expect("the empty overrides deserialize");
    overrides.host = Some("127.0.0.1".to_owned());
    overrides.port = Some(IntOrText::Value(1_i64));
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60_i64,
        redis_flush_size: None,
        default_major_version: 7_u32,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(SilentHooks),
        gate: Arc::new(AllowingGate),
    };
    connect(options, &BTreeMap::new())
        .await
        .expect("the cache opens without a server")
}

struct SilentHooks;

impl ServiceHooks for SilentHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn StdError + Send + Sync)) {}
}

struct AllowingGate;

impl BreakerGate for AllowingGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn StdError + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn StdError + Send + Sync)) {}
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        from_utf8(&bytes)
            .expect("the tracing writer stores UTF-8")
            .to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[rstest::rstest]
#[case::missing("{}", None)]
#[case::empty("{access_groups: []}", None)]
#[case::groups("{access_groups: [files, files]}", Some(vec![Json::Text(String::from("files")), Json::Text(String::from("files"))]))]
fn config_projects_access_groups(#[case] info: &str, #[case] expected: Option<Vec<Json>>) {
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o}}\n    model_info: {info}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let entry = model_entry(&config.model_list[0]);
    assert_eq!(
        entry.model_info.get("access_groups"),
        expected.map(Json::List).as_ref()
    );
}
