#![cfg(test)]

mod applied;
mod budgets;
mod settings;
mod strategies;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use betterlite_auth::fallback_budget::ROUTER_FALLBACK_BUDGET_CHECK;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup as _};
use betterlite_models::source::CatalogStore;
use betterlite_openai::compatible_models::TokenLimits;
use betterlite_router::deployment_identity::construct::ConstructionPolicy as _;
use betterlite_router::deployment_model_info::types::DiscoveredDeploymentModelInfo;
use betterlite_router::model_group_info::sources::{
    DeploymentInfo, GroupSources, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderResolver,
};
use betterlite_router::model_group_lookups::access_groups::AccessGroupMap;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router_ports::proxy_router::model_info::{
    RouterModelInfoLookup as _, SelfHostedLookups,
};
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_router::handle::RouterHandle;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::value::RawValue;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{Duration, timeout};

use super::catalog::{LiveLookup, LiveRuntime};
use super::{Admission, HandleRouter, RouterSlots, split_deployment};
use crate::db_config_overlay::route_installer::tests::capture_logs;
use crate::db_object_sync::search_tools::config::{ConfigSearchTool, ConfigSearchToolParams};
use crate::deployment_sync::ports::{DeploymentRouter as _, RouterBuild};
use crate::lifespan::router_boot::tests::support::{
    held_ollama_server, ollama_lookups, ollama_server, test_client,
};

pub(super) fn deployment(model_name: &str, id: &str) -> JsonObject {
    let mut litellm_params = JsonObject::new();
    litellm_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let mut model_info = JsonObject::new();
    model_info.insert("id".to_owned(), Json::Text(id.to_owned()));
    let mut entry = JsonObject::new();
    entry.insert("model_name".to_owned(), Json::Text(model_name.to_owned()));
    entry.insert("litellm_params".to_owned(), Json::Object(litellm_params));
    entry.insert("model_info".to_owned(), Json::Object(model_info));
    entry
}

fn set_info(entry: &mut JsonObject, key: &str, value: Json) {
    let Some(Json::Object(info)) = entry.get_mut("model_info") else {
        panic!("the deployment has a model_info object");
    };
    info.insert(key.to_owned(), value);
}

pub(super) fn build(deployments: Vec<JsonObject>) -> RouterBuild {
    RouterBuild {
        deployments,
        search_tools: None,
        fallback_budget_check: &ROUTER_FALLBACK_BUDGET_CHECK,
    }
}

fn router() -> (Arc<RouterHandle>, HandleRouter) {
    router_with_environment(BTreeMap::new())
}

fn router_with_environment(
    variables: BTreeMap<String, String>,
) -> (Arc<RouterHandle>, HandleRouter) {
    let lookups = SelfHostedLookups {
        client: test_client(),
        credentials: SelfHostedCredentials::default(),
    };
    port_with_lookups(variables, lookups)
}

pub(super) fn port_with_lookups(
    variables: BTreeMap<String, String>,
    lookups: SelfHostedLookups,
) -> (Arc<RouterHandle>, HandleRouter) {
    let handle = Arc::new(RouterHandle::from(Arc::new(CatalogStore::bundled())));
    let port = HandleRouter::new(
        RouterSlots {
            handle: &handle,
            strategies: &Arc::default(),
        },
        Arc::new(Mutex::new(variables)),
        SecretLookup::environment_only(),
        TimeZoneDatabase::from_env(),
        lookups,
    );
    (handle, port)
}

fn search_tool(name: &str) -> ConfigSearchTool {
    ConfigSearchTool {
        search_tool_id: Some(format!("id-{name}")),
        search_tool_name: name.to_owned(),
        litellm_params: ConfigSearchToolParams {
            search_provider: "tavily".to_owned(),
            api_key: None,
            api_base: None,
            extra: JsonMap::new(),
        },
        search_tool_info: None,
    }
}

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, JsonValue)> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), json(value)))
        .collect()
}

fn update(
    port: &HandleRouter,
    runtime: &mut RouterRuntimeSettings,
    entries: &[(&str, &str)],
) -> Result<(), RouterSettingsError> {
    let kwargs = pairs(entries);
    let mut apply =
        |target: &mut dyn RouterSettingsTarget| runtime.update_settings(target, &kwargs);
    port.with_settings_target(&mut apply)
}

fn target_error(result: Result<(), RouterSettingsError>) -> (String, String) {
    match result {
        Err(RouterSettingsError::Target { name, message }) => (name, message),
        Ok(()) => panic!("expected a settings target error, got success"),
        Err(error) => panic!("expected a settings target error, got {error}"),
    }
}

fn apply_ok(port: &HandleRouter, entries: &[(&str, &str)]) -> RouterRuntimeSettings {
    let mut runtime = RouterRuntimeSettings::default();
    update(port, &mut runtime, entries).unwrap();
    runtime
}

fn strategy_args_error(port: &HandleRouter, strategy: &str, args: &str) -> (String, String) {
    let quoted = format!("\"{strategy}\"");
    let object = format!("{{{args}}}");
    let mut runtime = RouterRuntimeSettings::default();
    let inputs: [(&str, &str); 2] = [
        ("routing_strategy", quoted.as_str()),
        ("routing_strategy_args", object.as_str()),
    ];
    target_error(update(port, &mut runtime, &inputs))
}

fn strategy_ok(port: &HandleRouter, value: &str) {
    let runtime = apply_ok(port, &[("routing_strategy", value)]);
    assert_eq!(runtime.values.get("routing_strategy"), Some(&json(value)));
}

fn usage_error(port: &HandleRouter, args: &str) -> (String, String) {
    strategy_args_error(port, "usage-based-routing", args)
}

fn strategy_args_ok(port: &HandleRouter, strategy: &str, args: &str) {
    let quoted = serde_json::to_string(strategy).unwrap();
    let runtime = apply_ok(
        port,
        &[
            ("routing_strategy", quoted.as_str()),
            ("routing_strategy_args", args),
        ],
    );
    assert_eq!(
        runtime.values.get("routing_strategy_args"),
        Some(&json(args))
    );
    let applied = port.handle.get().unwrap().applied_settings();
    assert_eq!(applied.strategy.unwrap().strategy.wire_name(), strategy);
}

fn latency_error(port: &HandleRouter, args: &str) -> (String, String) {
    strategy_args_error(port, "latency-based-routing", args)
}

fn lar1_error(port: &HandleRouter, args: &str) -> (String, String) {
    target_error(update(
        port,
        &mut RouterRuntimeSettings::default(),
        &[
            ("routing_strategy", r#""lar1""#),
            ("routing_strategy_args", args),
        ],
    ))
}

fn groups_ok(port: &HandleRouter, groups: &str) -> RouterRuntimeSettings {
    apply_ok(port, &[("routing_groups", groups)])
}

fn assert_groups_error(port: &HandleRouter, groups: &str, expected: &str) {
    let (name, message) = target_error(update(
        port,
        &mut RouterRuntimeSettings::default(),
        &[("routing_groups", groups)],
    ));
    assert_eq!(name, "init_routing_groups");
    assert!(message.contains(expected), "{message}");
}

fn access_groups(router: &ProxyRouter) -> AccessGroupMap {
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    queries
        .access_groups
        .get_model_access_groups(&queries.lookup, None, None, None)
        .unwrap()
}

struct CountingInfo {
    calls: Arc<AtomicU64>,
}

impl DeploymentInfo for CountingInfo {
    type Error = Infallible;

    fn info(
        &self,
        _model_id: &str,
        _model_name: &str,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Result<Option<JsonObject>, Infallible>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut metadata = JsonObject::new();
        metadata.insert("mode".to_owned(), Json::Text("chat".to_owned()));
        ready(Ok(Some(metadata)))
    }
}

struct StubProviders;

impl ProviderResolver for StubProviders {
    type Error = Infallible;

    fn resolve_provider(
        &self,
        request: &ProviderRequest<'_>,
    ) -> Result<ProviderAnswer, ProviderFailure<Infallible>> {
        Ok(ProviderAnswer {
            litellm_model: request.model.to_owned(),
            provider: "openai".to_owned(),
        })
    }
}

struct NoParameters;

impl SupportedParameterSource for NoParameters {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        Ok(None)
    }
}

fn group_info_present(router: &ProxyRouter, info: &CountingInfo) -> bool {
    let providers = StubProviders;
    let parameters = NoParameters;
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    let costs = router.costs();
    let sources = GroupSources {
        deployment_info: info,
        providers: &providers,
        parameters: &parameters,
        cost_map: &costs.map,
        fast_mode_catalog: &costs.fast_mode,
    };
    let mut keys = ModelCostKeys::default();
    queries
        .cached_model_group_info(&sources, "gpt-4o", &mut keys)
        .now_or_never()
        .unwrap()
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn build_installs_a_router_the_handle_returns() {
    let (handle, port) = router();
    let store = handle.cost_store();
    let (logs, _guard) = capture_logs();
    assert!(!port.exists());
    assert!(port.model_ids().is_empty());
    assert_eq!(port.db_model("dep-1"), None);

    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    assert!(port.exists());
    assert!(
        !logs
            .text()
            .contains("another load installed the router first")
    );
    let installed = handle.get().unwrap();
    assert!(Arc::ptr_eq(&installed.lookup.model_cost, &store));
    assert_eq!(port.model_ids(), BTreeSet::from(["dep-1".to_owned()]));
    assert_eq!(port.db_model("dep-1"), Some(false));
    assert_eq!(port.db_model("missing"), None);
}

#[tokio::test]
async fn build_uses_the_shared_environment_for_deployment_activity() {
    let environment = BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]);
    let (handle, port) = router_with_environment(environment);
    let mut active = deployment("gpt-4o", "active");
    set_info(
        &mut active,
        "supported_environments",
        Json::List(vec![Json::Text("production".to_owned())]),
    );
    let mut inactive = deployment("gpt-4o", "inactive");
    set_info(
        &mut inactive,
        "supported_environments",
        Json::List(vec![Json::Text("staging".to_owned())]),
    );

    port.build(build(vec![active, inactive])).await;

    assert_eq!(handle.get().unwrap().catalog_snapshot().models.len(), 1);
}

#[tokio::test]
async fn build_keeps_the_cache_flag_and_router_across_a_rebuild() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;
    let first = handle.get().unwrap();
    first.enable_cache_responses();

    port.build(build(vec![deployment("gpt-4o", "dep-2")])).await;

    let second = handle.get().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(second.cache_responses.load(Ordering::SeqCst));
    assert_eq!(port.model_ids(), BTreeSet::from(["dep-1".to_owned()]));
}

#[tokio::test]
async fn db_model_reports_the_model_info_flag() {
    let (handle, port) = router();
    let mut entry = deployment("gpt-4o", "dep-db");
    set_info(&mut entry, "db_model", Json::Bool(true));
    port.build(build(vec![entry])).await;

    assert_eq!(port.db_model("dep-db"), Some(true));
    let router = handle.get().unwrap();
    let snapshot = router.catalog_snapshot();
    assert_eq!(
        snapshot.models[0].model_info.get("db_model"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn build_filters_malformed_deployments_and_installs_search_tools() {
    let (handle, port) = router();
    let mut bad_params = deployment("gpt-4o", "bad-params");
    bad_params.insert("litellm_params".to_owned(), Json::Text("none".to_owned()));
    let mut tools = build(vec![
        deployment("gpt-4o", "dep-1"),
        JsonObject::new(),
        bad_params,
    ]);
    tools.search_tools = Some(vec![search_tool("web")]);

    port.build(tools).await;

    assert_eq!(port.model_ids(), BTreeSet::from(["dep-1".to_owned()]));
    let installed = handle.get().unwrap();
    assert_eq!(
        installed.search_tools.tool_names(),
        vec![Some("web".to_owned())]
    );
}

#[tokio::test]
async fn set_search_tools_replaces_the_router_list() {
    let (handle, port) = router();
    let mut initial = build(vec![deployment("gpt-4o", "dep-1")]);
    initial.search_tools = Some(vec![search_tool("web")]);
    port.build(initial).await;
    let installed = handle.get().unwrap();
    assert_eq!(
        installed.search_tools.tool_names(),
        vec![Some("web".to_owned())]
    );

    port.set_search_tools(vec![search_tool("docs"), search_tool("wiki")]);
    assert_eq!(
        installed.search_tools.tool_names(),
        vec![Some("docs".to_owned()), Some("wiki".to_owned())]
    );

    port.set_search_tools(Vec::new());
    assert!(installed.search_tools.entries().is_empty());
}

#[test]
fn updates_without_a_router_do_nothing() {
    let (handle, port) = router();

    assert!(!port.upsert_deployment(deployment("gpt-4o", "dep-1")));
    port.delete_deployment("dep-1");
    port.set_search_tools(vec![search_tool("web")]);

    assert!(!port.exists());
    assert!(handle.get().is_none());
}

#[test]
fn split_deployment_reads_the_fields_and_keeps_the_rest_as_extra() {
    let mut entry = deployment("chat", "dep-1");
    entry.insert(
        "api_base".to_owned(),
        Json::Text("http://localhost".to_owned()),
    );

    let parts = split_deployment(entry).unwrap();

    assert_eq!(parts.model_name, "chat");
    assert!(parts.litellm_params.contains_key("model"));
    assert_eq!(
        parts.model_info.get("id"),
        Some(&Json::Text("dep-1".to_owned()))
    );
    assert_eq!(
        parts.extra.get("api_base"),
        Some(&Json::Text("http://localhost".to_owned()))
    );
    assert!(!parts.extra.contains_key("model_name"));
    assert!(!parts.extra.contains_key("litellm_params"));
    assert!(!parts.extra.contains_key("model_info"));
}

#[test]
fn split_deployment_treats_absent_or_null_model_info_as_empty() {
    let mut absent = deployment("chat", "dep-1");
    absent.shift_remove("model_info");
    let parts = split_deployment(absent).unwrap();
    assert!(parts.model_info.is_empty());

    let mut nulled = deployment("chat", "dep-1");
    nulled.insert("model_info".to_owned(), Json::Null);
    let null_parts = split_deployment(nulled).unwrap();
    assert!(null_parts.model_info.is_empty());
}

#[test]
fn split_deployment_rejects_bad_model_name_and_litellm_params() {
    let mut missing_name = deployment("chat", "dep-1");
    missing_name.shift_remove("model_name");
    assert!(split_deployment(missing_name).is_none());

    let mut wrong_name = deployment("chat", "dep-1");
    wrong_name.insert("model_name".to_owned(), Json::Bool(true));
    assert!(split_deployment(wrong_name).is_none());

    let mut missing_params = deployment("chat", "dep-1");
    missing_params.shift_remove("litellm_params");
    assert!(split_deployment(missing_params).is_none());

    let mut null_params = deployment("chat", "dep-1");
    null_params.insert("litellm_params".to_owned(), Json::Null);
    assert!(split_deployment(null_params).is_none());

    let mut list_params = deployment("chat", "dep-1");
    list_params.insert("litellm_params".to_owned(), Json::List(Vec::new()));
    assert!(split_deployment(list_params).is_none());
}

#[test]
fn split_deployment_rejects_a_non_object_model_info() {
    let (logs, _guard) = capture_logs();
    let mut list_info = deployment("chat", "dep-1");
    list_info.insert("model_info".to_owned(), Json::List(Vec::new()));
    assert!(split_deployment(list_info).is_none());
    assert!(logs.text().contains("a deployment field is not an object"));

    let mut bool_info = deployment("chat", "dep-1");
    bool_info.insert("model_info".to_owned(), Json::Bool(false));
    assert!(split_deployment(bool_info).is_none());
}

#[tokio::test]
async fn upsert_adds_changes_and_reports_unchanged_deployments() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;
    let mut added = deployment("gpt-4o", "dep-2");
    set_info(&mut added, "db_model", Json::Bool(true));

    assert!(port.upsert_deployment(added.clone()));
    assert_eq!(
        port.model_ids(),
        BTreeSet::from(["dep-1".to_owned(), "dep-2".to_owned()])
    );
    assert_eq!(port.db_model("dep-2"), Some(true));
    assert!(!port.upsert_deployment(added.clone()));

    let mut changed = added;
    changed.insert("model_name".to_owned(), Json::Text("other-chat".to_owned()));
    assert!(port.upsert_deployment(changed));

    let snapshot = handle.get().unwrap().catalog_snapshot();
    let changed_row = snapshot
        .models
        .iter()
        .find(|model| model.id() == Some("dep-2"))
        .unwrap();
    assert_eq!(changed_row.model_name, "other-chat");
}

#[tokio::test]
async fn upsert_inherits_the_backend_cache_price() {
    let (handle, port) = router();
    port.build(build(Vec::new())).await;
    let mut entry = deployment("chat", "priced");
    let Some(Json::Object(params)) = entry.get_mut("litellm_params") else {
        panic!("missing deployment parameters");
    };
    params.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    params.insert(
        "input_cost_per_token".to_owned(),
        Json::Number(serde_json::Number::from(1_i32)),
    );
    assert!(port.upsert_deployment(entry));
    let installed = handle.get().unwrap();
    let registry = installed.registry.lock().unwrap();
    let Some(Json::Object(price)) = registry.model_cost.get("priced") else {
        panic!("missing deployment price");
    };
    assert!(matches!(
        price.get("cache_read_input_token_cost"),
        Some(Json::Number(_))
    ));
    drop(registry);
}

#[tokio::test]
async fn busy_environment_logs_the_skipped_router_operation_and_deployment() {
    let (_handle, port) = router();
    let (logs, _guard) = capture_logs();
    let busy = port.environment.try_lock().unwrap();
    port.build(build(Vec::new())).await;
    drop(busy);
    assert!(!port.exists());
    assert!(logs.text().contains("build router"));

    port.build(build(vec![deployment("chat", "old-id")])).await;
    let held = port.environment.try_lock().unwrap();
    assert!(!port.upsert_deployment(deployment("chat", "new-id")));
    port.delete_deployment("old-id");
    drop(held);
    assert_eq!(port.model_ids(), BTreeSet::from(["old-id".to_owned()]));
    let messages = logs.text();
    assert!(messages.contains("upsert deployment new-id"));
    assert!(messages.contains("delete deployment old-id"));
}

#[tokio::test]
async fn upsert_drops_invalid_deployments_without_changing_the_catalog() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    assert!(!port.upsert_deployment(JsonObject::new()));
    let mut bad_id = deployment("gpt-4o", "dep-2");
    set_info(&mut bad_id, "id", Json::Bool(true));
    assert!(!port.upsert_deployment(bad_id));
    let mut bad_provider = deployment("gpt-4o", "dep-2");
    let Some(Json::Object(params)) = bad_provider.get_mut("litellm_params") else {
        panic!("the deployment has a litellm_params object");
    };
    params.insert(
        "model".to_owned(),
        Json::Text("no-such-provider/mystery".to_owned()),
    );
    assert!(!port.upsert_deployment(bad_provider));

    assert_eq!(port.model_ids(), BTreeSet::from(["dep-1".to_owned()]));
    let snapshot = handle.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
}

#[rstest]
#[case::access_windows("access_windows")]
#[case::supported_environments("supported_environments")]
#[tokio::test]
async fn live_upsert_keeps_malformed_window_and_environment_metadata(#[case] field: &str) {
    let (handle, port) = router();
    port.build(build(Vec::new())).await;
    let mut entry = deployment("gpt-4o", "dep-2");
    let malformed = Json::Text("not-a-list".to_owned());
    set_info(&mut entry, field, malformed.clone());

    assert!(port.upsert_deployment(entry));
    assert_eq!(port.model_ids(), BTreeSet::from(["dep-2".to_owned()]));
    let snapshot = handle.get().unwrap().catalog_snapshot();
    let row = snapshot.models.first().unwrap();
    assert_eq!(row.id(), Some("dep-2"));
    assert_eq!(row.model_info.get(field), Some(&malformed));
}

#[tokio::test]
async fn live_upsert_preserves_deployments_for_other_environments() {
    let environment = BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]);
    let (handle, port) = router_with_environment(environment);
    port.build(build(Vec::new())).await;
    let mut active = deployment("gpt-4o", "active");
    set_info(
        &mut active,
        "supported_environments",
        Json::List(vec![Json::Text("production".to_owned())]),
    );
    let mut inactive = deployment("gpt-4o", "inactive");
    set_info(
        &mut inactive,
        "supported_environments",
        Json::List(vec![Json::Text("staging".to_owned())]),
    );

    assert!(port.upsert_deployment(active));
    assert!(port.upsert_deployment(inactive));
    let snapshot = handle.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 2);
    let other = snapshot
        .models
        .iter()
        .find(|spec| spec.id() == Some("inactive"))
        .unwrap();
    assert_eq!(
        other.model_info.get("supported_environments"),
        Some(&Json::List(vec![Json::Text("staging".to_owned())]))
    );
}

#[tokio::test]
async fn construction_policy_checks_windows_and_environment_before_admission() {
    let (handle, port) = router();
    port.build(build(Vec::new())).await;
    let installed = handle.get().unwrap();
    let cost_snapshot = installed.lookup.model_cost.load();
    let resolution = installed.lookup.resolution(&cost_snapshot);
    let policy = LiveRuntime {
        router_handle: &handle,
        strategies: port.strategies.get(),
        admission: Admission::default(),
        router: &installed,
        environment: Some("production"),
        timezones: &port.timezones,
        resolution: &resolution,
    };
    let mut info = JsonObject::new();
    policy.check_access_windows(&info, "chat").unwrap();
    assert!(policy.is_active_for_environment(&info).unwrap());
    info.insert("access_windows".to_owned(), Json::Text("bad".to_owned()));
    let error = policy.check_access_windows(&info, "chat").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid model_info.access_windows")
    );
    info.insert(
        "supported_environments".to_owned(),
        Json::List(vec![Json::Text("staging".to_owned())]),
    );
    assert!(!policy.is_active_for_environment(&info).unwrap());
}

#[tokio::test]
async fn delete_trims_the_catalog_and_drops_discovered_info() {
    let (handle, port) = router();
    port.build(build(vec![
        deployment("gpt-4o", "dep-1"),
        deployment("gpt-4o", "dep-2"),
    ]))
    .await;
    let router = handle.get().unwrap();
    router.discovery.store(
        "dep-2",
        DiscoveredDeploymentModelInfo {
            catalog: router.catalog_snapshot(),
            index: 1,
            limits: TokenLimits::default(),
        },
    );
    assert!(router.discovery.get("dep-2").is_some());

    port.delete_deployment("dep-2");

    assert_eq!(port.model_ids(), BTreeSet::from(["dep-1".to_owned()]));
    assert!(router.discovery.get("dep-2").is_none());

    port.delete_deployment("missing");
    assert_eq!(port.model_ids(), BTreeSet::from(["dep-1".to_owned()]));
}

#[tokio::test]
async fn upsert_invalidates_the_access_groups_cache() {
    let (handle, port) = router();
    let mut first = deployment("gpt-4o", "dep-1");
    set_info(
        &mut first,
        "access_groups",
        Json::List(vec![Json::Text("alpha".to_owned())]),
    );
    port.build(build(vec![first])).await;
    let installed = handle.get().unwrap();
    let before = access_groups(&installed);
    assert_eq!(before.len(), 1);
    assert_eq!(
        before.get("alpha").unwrap().first().map(String::as_str),
        Some("gpt-4o")
    );

    let mut second = deployment("gpt-4o", "dep-1");
    set_info(
        &mut second,
        "access_groups",
        Json::List(vec![Json::Text("beta".to_owned())]),
    );
    assert!(port.upsert_deployment(second));

    let after = access_groups(&installed);
    assert_eq!(after.len(), 1);
    assert!(!after.contains_key("alpha"));
    assert_eq!(
        after.get("beta").unwrap().first().map(String::as_str),
        Some("gpt-4o")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn upsert_invalidates_the_model_group_info_cache() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;
    let installed = handle.get().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let info = CountingInfo {
        calls: Arc::clone(&calls),
    };
    assert!(group_info_present(&installed, &info));
    assert!(group_info_present(&installed, &info));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut changed = deployment("gpt-4o", "dep-1");
    set_info(&mut changed, "origin", Json::Text("db".to_owned()));
    assert!(port.upsert_deployment(changed));
    assert!(group_info_present(&installed, &info));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn routing_group_updates_invalidate_the_model_group_info_cache() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;
    let installed = handle.get().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let info = CountingInfo {
        calls: Arc::clone(&calls),
    };
    assert!(group_info_present(&installed, &info));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    apply_ok(&port, &[("routing_groups", "[]")]);
    assert!(group_info_present(&installed, &info));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn seed_read_caches(router: &ProxyRouter) {
    let record =
        RawValue::from_string(r#"{"key":"probe"}"#.to_owned()).expect("the probe record parses");
    let snapshot = router.live_snapshot();
    snapshot.model_info_cache.remember("probe", None, &record);
    snapshot
        .metadata_caches
        .full
        .remember("probe", None, &record);
    snapshot
        .metadata_caches
        .helper
        .remember("probe", None, &record);
}

fn read_cache_sizes(router: &ProxyRouter) -> (usize, usize, usize) {
    let snapshot = router.live_snapshot();
    (
        snapshot.model_info_cache.cache_info().currsize,
        snapshot.metadata_caches.full.cache_info().currsize,
        snapshot.metadata_caches.helper.cache_info().currsize,
    )
}

#[tokio::test]
async fn live_lookup_clears_the_router_read_caches() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;
    let installed = handle.get().expect("the router is installed");
    seed_read_caches(&installed);
    assert_eq!(read_cache_sizes(&installed), (1, 1, 1));
    let lookup = LiveLookup {
        router: installed.as_ref(),
    };
    lookup.clear_caches();
    assert_eq!(read_cache_sizes(&installed), (0, 0, 0));
}

#[tokio::test]
async fn settings_update_clears_the_router_read_caches() {
    let (handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;
    let installed = handle.get().expect("the router is installed");
    seed_read_caches(&installed);
    assert_eq!(read_cache_sizes(&installed), (1, 1, 1));
    apply_ok(&port, &[("routing_groups", "[]")]);
    assert_eq!(read_cache_sizes(&installed), (0, 0, 0));
}

fn backend_deployment(model_name: &str, id: &str, model: &str) -> JsonObject {
    let mut entry = deployment(model_name, id);
    let Some(Json::Object(params)) = entry.get_mut("litellm_params") else {
        panic!("missing deployment parameters");
    };
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    entry
}

fn ollama_deployment(id: &str) -> JsonObject {
    backend_deployment("runtime", id, "ollama/test-runtime")
}

fn assert_ollama_metadata(info: &JsonObject, context: i64) {
    assert_eq!(
        info.get("key"),
        Some(&Json::Text("test-runtime".to_owned()))
    );
    assert_eq!(
        info.get("max_input_tokens"),
        Some(&Json::Number(serde_json::Number::from(context)))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_ollama_metadata_stays_static() {
    let (base, calls, _tasks) = ollama_server().await;
    let (handle, port) = port_with_lookups(BTreeMap::new(), ollama_lookups(base));
    port.build(build(Vec::new())).await;
    assert!(port.upsert_deployment(ollama_deployment("ollama-db")));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let installed = handle.get().expect("the live router is installed");
    let first = installed
        .model_info("ollama/test-runtime", None)
        .expect("the registered model info");
    assert_ollama_metadata(&first, 8192);
    LiveLookup { router: &installed }.clear_caches();
    assert_eq!(
        installed.model_info("ollama/test-runtime", None),
        Some(first)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_read_avoids_stale_cache() {
    let (base, calls, received, release, _tasks) = held_ollama_server().await;
    let (handle, port) = port_with_lookups(BTreeMap::new(), ollama_lookups(base));
    port.build(build(Vec::new())).await;
    let installed = handle.get().expect("the live router is installed");
    let mut reads = JoinSet::new();
    let reading = Arc::clone(&installed);
    reads.spawn(async move { reading.model_info("ollama/test-runtime", None) });
    assert!(
        timeout(Duration::from_secs(5), received.notified())
            .await
            .is_ok(),
        "the in-flight model info read reaches Ollama"
    );
    assert!(port.upsert_deployment(ollama_deployment("ollama-db")));
    release.notify_one();
    let stale = reads
        .join_next()
        .await
        .expect("the in-flight read finishes")
        .expect("the in-flight task succeeds")
        .expect("the old-snapshot read resolves");
    assert_eq!(
        stale.get("max_input_tokens"),
        Some(&Json::Number(serde_json::Number::from(2048_i64)))
    );
    let fresh = installed
        .model_info("ollama/test-runtime", None)
        .expect("the stored snapshot read resolves");
    assert_eq!(
        fresh.get("key"),
        Some(&Json::Text("test-runtime".to_owned()))
    );
    assert_eq!(
        fresh.get("max_input_tokens"),
        Some(&Json::Number(serde_json::Number::from(8192_i64)))
    );
    assert_eq!(fresh.get("supports_vision"), Some(&Json::Null));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn acme_deployment() -> JsonObject {
    let mut entry = backend_deployment("acme", "acme-id", "openai/acme-finetune");
    set_info(
        &mut entry,
        "max_input_tokens",
        Json::Number(serde_json::Number::from(4096_i64)),
    );
    entry
}

#[tokio::test]
async fn cost_map_follows_an_upserted_deployment() {
    let (handle, port) = router();
    port.build(build(Vec::new())).await;
    let installed = handle.get().expect("the router is installed");
    let built = installed.cost_map_snapshot();
    assert!(!built.entries.contains_key("openai/acme-finetune"));
    assert!(port.upsert_deployment(acme_deployment()));
    let refreshed = installed.cost_map_snapshot();
    assert!(refreshed.entries.contains_key("openai/acme-finetune"));
    assert!(!built.entries.contains_key("openai/acme-finetune"));
    let info = installed
        .model_info("openai/acme-finetune", None)
        .expect("the registered model info");
    assert_eq!(
        info.get("max_input_tokens"),
        Some(&Json::Number(serde_json::Number::from(4096_i64)))
    );
    assert!(!port.upsert_deployment(acme_deployment()));
    assert!(Arc::ptr_eq(&refreshed, &installed.cost_map_snapshot()));
}

#[tokio::test]
async fn budget_upsert_refreshes_only_changes_and_delete_releases() {
    let (state, port, tasks) = budgets::installed().await;
    port.build(build(Vec::new())).await;
    let installed = state.shared.router.budgets.current().unwrap();
    let windows = &installed.runtime.windows;
    assert!(port.upsert_deployment(budgets::entry("1")));
    let added = windows.load_full();
    let initial = added.deployment.as_ref().unwrap().get("live").unwrap();
    assert_eq!(initial.max_budget, Decimal::ONE);
    assert!(!port.upsert_deployment(budgets::entry("1")));
    assert!(Arc::ptr_eq(&added, &windows.load_full()));
    assert!(port.upsert_deployment(budgets::entry("2")));
    let updated = windows.load_full();
    let budget = updated.deployment.as_ref().unwrap().get("live").unwrap();
    assert_eq!(budget.max_budget, Decimal::TWO);
    port.delete_deployment("unknown");
    assert!(Arc::ptr_eq(&updated, &windows.load_full()));
    port.delete_deployment("live");
    assert!(windows.load().deployment.is_none());
    tasks.close();
    timeout(Duration::from_secs(2), tasks.wait()).await.unwrap();
}
