#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::{Capability, ModelGroupInfo};
use betterlite_server_management::list_api::memory::Cell;
use betterlite_server_management::list_api::plan::types::{ComparisonOp, FilterOp, FilterType};
use betterlite_server_management::management_envelopes::{
    FacetListResponse, ListResponse, ProblemDetail,
};
use betterlite_server_management::model_management::group_info::ModelGroupInfoProxy;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::error::{
    FACET_FAILURE_DETAIL, HubProblem, LIST_FAILURE_DETAIL, ModelHubError, hub_problem,
};
use super::health::{
    HealthCheck, HealthSnapshot, attach_legacy_health, health_enricher, legacy_health_map,
    snapshot_map, with_health,
};
use super::legacy::legacy_model_hub;
use super::ports::{
    CatalogError, HealthSnapshots, ModelGroupCatalog, PublicModelGroups, RouterSource,
};
use super::rows::{cells, feature_cells, published_rows};
use super::spec::{facet_field, list_spec};
use super::{ModelHubState, model_hub_facet, model_hub_list};

struct Groups {
    groups: Option<Vec<String>>,
}

impl PublicModelGroups for Groups {
    fn groups(&self) -> Option<Vec<String>> {
        self.groups.clone()
    }
}

// the router slot as RouterHandle holds it, so a test can install a router after the state is built
struct InstalledRouter(Mutex<Option<Arc<dyn ModelGroupCatalog>>>);

impl RouterSource for InstalledRouter {
    fn current(&self) -> Option<Arc<dyn ModelGroupCatalog>> {
        self.0.lock().expect("the router slot").clone()
    }
}

struct Catalog {
    groups: BTreeMap<String, Option<ModelGroupInfo>>,
    fail: bool,
}

impl ModelGroupCatalog for Catalog {
    fn model_group_info(&self, name: &str) -> Result<Option<ModelGroupInfo>, CatalogError> {
        if self.fail {
            return Err(CatalogError::Lookup(GroupInfoError::Totals));
        }
        Ok(self.groups.get(name).cloned().flatten())
    }
}

struct Health {
    checks: Vec<HealthCheck>,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl HealthSnapshots for Health {
    async fn latest(&self) -> Vec<HealthCheck> {
        self.calls.lock().expect("the call log").push(Vec::new());
        self.checks.clone()
    }

    async fn latest_for_models(&self, model_names: &[String]) -> Vec<HealthCheck> {
        self.calls
            .lock()
            .expect("the call log")
            .push(model_names.to_vec());
        self.checks
            .iter()
            .filter(|check| model_names.contains(&check.model_name))
            .cloned()
            .collect()
    }
}

fn group(name: &str) -> ModelGroupInfo {
    ModelGroupInfo {
        model_group: name.to_owned(),
        providers: Vec::new(),
        max_input_tokens: None,
        max_output_tokens: None,
        input_cost_per_token: None,
        output_cost_per_token: None,
        input_cost_per_pixel: None,
        mode: Some(String::from("chat")),
        tpm: None,
        rpm: None,
        itpm: None,
        otpm: None,
        capabilities: BTreeSet::new(),
        supports_fast_mode: false,
        supported_reasoning_efforts: None,
        supported_openai_params: Some(Vec::new()),
        clientside_auth: None,
    }
}

fn catalog(entries: &[(&str, Option<ModelGroupInfo>)]) -> Catalog {
    Catalog {
        groups: entries
            .iter()
            .map(|(name, info)| ((*name).to_owned(), info.clone()))
            .collect(),
        fail: false,
    }
}

fn failing_catalog() -> Catalog {
    Catalog {
        groups: BTreeMap::new(),
        fail: true,
    }
}

fn health(checks: &[HealthCheck]) -> Health {
    Health {
        checks: checks.to_vec(),
        calls: Arc::new(Mutex::new(Vec::new())),
    }
}

fn state(
    catalog: Option<Catalog>,
    groups: Option<Vec<String>>,
    checks: Option<Health>,
) -> ModelHubState {
    let catalog_port: Option<Arc<dyn ModelGroupCatalog>> =
        catalog.map(|source| -> Arc<dyn ModelGroupCatalog> { Arc::new(source) });
    let health_port: Option<Arc<dyn HealthSnapshots>> =
        checks.map(|source| -> Arc<dyn HealthSnapshots> { Arc::new(source) });
    ModelHubState {
        catalog: Arc::new(InstalledRouter(Mutex::new(catalog_port))),
        public_model_groups: Arc::new(Groups { groups }),
        health: health_port,
    }
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn row(name: &str) -> ModelGroupInfoProxy {
    ModelGroupInfoProxy::row(Some(&group(name)), name, true)
}

fn check(name: &str, model_id: Option<&str>, status: &str) -> HealthCheck {
    HealthCheck {
        model_name: name.to_owned(),
        model_id: model_id.map(str::to_owned),
        status: status.to_owned(),
        response_time_ms: None,
        checked_at: None,
    }
}

fn stamp() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123000+00:00")
        .expect("the timestamp parses")
        .with_timezone(&Utc)
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    String::from_utf8(bytes.to_vec()).expect("the body is UTF-8")
}

fn content_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .expect("the content type is set")
        .to_str()
        .expect("the content type is ASCII")
        .to_owned()
}

fn decoded<T>(text: &str) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_str(text).expect("the body is the expected JSON")
}

#[derive(Deserialize)]
struct RowBody {
    model_group: String,
    providers: Vec<String>,
    mode: Option<String>,
    is_public_model_group: bool,
    supports_fast_mode: bool,
    health_status: Option<String>,
    health_response_time: Option<f64>,
    health_checked_at: Option<String>,
}

#[derive(Deserialize)]
struct ValidationBody {
    detail: Vec<ValidationEntry>,
}

#[derive(Deserialize)]
struct ValidationEntry {
    r#type: String,
    loc: Vec<String>,
    msg: String,
}

fn rows_of(text: &str) -> Vec<RowBody> {
    decoded(text)
}

fn listed_of(text: &str) -> ListResponse<RowBody> {
    decoded(text)
}

#[test]
fn published_rows_requires_a_router() {
    let result = published_rows(None, Some(&names(&["a"])));
    assert!(matches!(result, Err(ModelHubError::NoRouter)));
}

#[test]
fn published_rows_without_public_groups_is_empty() {
    let source = catalog(&[("a", Some(group("a")))]);
    let rows = published_rows(Some(&source), None).expect("the rows");
    assert!(rows.is_empty());
}

#[test]
fn published_rows_dedupes_and_defaults() {
    let source = catalog(&[
        (
            "b",
            Some(ModelGroupInfo {
                mode: Some(String::from("embedding")),
                ..group("b")
            }),
        ),
        ("ghost", None),
    ]);
    let rows =
        published_rows(Some(&source), Some(&names(&["b", "a", "ghost", "b"]))).expect("the rows");
    let order: Vec<&str> = rows
        .iter()
        .map(|entry| entry.model_group.as_str())
        .collect();
    assert_eq!(order, ["b", "a", "ghost"]);
    let ghost = &rows[2];
    assert!(ghost.providers.is_empty());
    assert_eq!(ghost.mode.as_deref(), Some("chat"));
    assert_eq!(ghost.supported_openai_params, Some(Vec::new()));
    assert!(!ghost.supports_fast_mode.0);
    assert!(rows.iter().all(|entry| entry.is_public_model_group.0));
}

#[test]
fn published_rows_marks_by_the_row_model_group() {
    let source = catalog(&[("alias", Some(group("internal")))]);
    let rows = published_rows(Some(&source), Some(&names(&["alias"]))).expect("the rows");
    assert_eq!(rows[0].model_group, "internal");
    assert!(!rows[0].is_public_model_group.0);
}

#[test]
fn published_rows_marks_a_row_published_under_its_own_name() {
    let source = catalog(&[("internal", Some(group("internal")))]);
    let rows = published_rows(Some(&source), Some(&names(&["internal"]))).expect("the rows");
    assert!(rows[0].is_public_model_group.0);
}

#[test]
fn published_rows_reports_a_catalog_failure() {
    let source = failing_catalog();
    let result = published_rows(Some(&source), Some(&names(&["a"])));
    assert!(matches!(
        result,
        Err(ModelHubError::Catalog(CatalogError::Lookup(
            GroupInfoError::Totals
        )))
    ));
}

#[test]
fn cells_carry_every_filterable_field() {
    let info = ModelGroupInfo {
        providers: names(&["openai", "azure"]),
        max_input_tokens: Some(rust_decimal::Decimal::new(128_000, 0)),
        max_output_tokens: Some(rust_decimal::Decimal::new(4_096, 0)),
        input_cost_per_token: Some(rust_decimal::Decimal::new(5, 6)),
        rpm: Some(100),
        capabilities: BTreeSet::from([Capability::Vision]),
        supports_fast_mode: true,
        ..group("gpt")
    };
    let proxy = ModelGroupInfoProxy::row(Some(&info), "gpt", true);
    let record = cells(&proxy);
    let gpt = Cell::Text(String::from("gpt"));
    assert_eq!(record.get("model_group"), Some(&gpt));
    assert_eq!(record.get("mode"), Some(&Cell::Text(String::from("chat"))));
    let providers = vec![
        Cell::Text(String::from("openai")),
        Cell::Text(String::from("azure")),
    ];
    assert_eq!(record.get("providers"), Some(&Cell::Repeated(providers)));
    let features = vec![
        Cell::Text(String::from("fast_mode")),
        Cell::Text(String::from("vision")),
    ];
    assert_eq!(record.get("features"), Some(&Cell::Repeated(features)));
    assert_eq!(
        record.get("max_input_tokens"),
        Some(&Cell::Money(rust_decimal::Decimal::new(128_000, 0)))
    );
    assert_eq!(
        record.get("max_output_tokens"),
        Some(&Cell::Money(rust_decimal::Decimal::new(4_096, 0)))
    );
    assert_eq!(record.get("rpm"), Some(&Cell::Int(100)));
    assert_eq!(record.get("tpm"), Some(&Cell::Null));
    assert_eq!(record.get("output_cost_per_token"), Some(&Cell::Null));
}

#[test]
fn cells_read_a_missing_mode_as_null() {
    let info = ModelGroupInfo {
        mode: None,
        ..group("plain")
    };
    let proxy = ModelGroupInfoProxy::row(Some(&info), "plain", true);
    assert_eq!(cells(&proxy).get("mode"), Some(&Cell::Null));
}

#[test]
fn features_are_sorted_capability_names() {
    let info = ModelGroupInfo {
        capabilities: BTreeSet::from([
            Capability::FunctionCalling,
            Capability::ParallelFunctionCalling,
            Capability::Reasoning,
            Capability::UrlContext,
        ]),
        ..group("flags")
    };
    let proxy = ModelGroupInfoProxy::row(Some(&info), "flags", true);
    assert_eq!(
        feature_cells(&proxy),
        vec![
            Cell::Text(String::from("function_calling")),
            Cell::Text(String::from("parallel_function_calling")),
            Cell::Text(String::from("reasoning")),
            Cell::Text(String::from("url_context")),
        ]
    );
}

#[test]
fn legacy_health_map_keys_by_model_id_and_model_name() {
    let mut named = check("named", None, "healthy");
    named.checked_at = Some(stamp());
    let with_id = check("with-id", Some("dep-1"), "unhealthy");
    let empty_id = check("empty-id", Some(""), "healthy");
    let map = legacy_health_map(&[named, with_id, empty_id]);
    assert_eq!(map["dep-1"].status.as_deref(), Some("unhealthy"));
    assert_eq!(map["with-id"].status.as_deref(), Some("unhealthy"));
    assert_eq!(map["empty-id"].status.as_deref(), Some("healthy"));
    assert_eq!(
        map["named"].checked_at.as_deref(),
        Some("2026-01-02T03:04:05.123000+00:00")
    );
    assert_eq!(map.len(), 4);
}

#[test]
fn legacy_health_map_skips_an_empty_key_and_takes_the_last_row() {
    let empty = check("", None, "healthy");
    let first = check("model", None, "healthy");
    let second = check("model", None, "unhealthy");
    let map = legacy_health_map(&[empty, first, second]);
    assert_eq!(map.len(), 1);
    assert_eq!(map["model"].status.as_deref(), Some("unhealthy"));
}

#[test]
fn legacy_health_map_isoformats_whole_seconds_without_a_fraction() {
    let mut whole = check("model", None, "healthy");
    whole.checked_at = Some(
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00")
            .expect("the timestamp parses")
            .with_timezone(&Utc),
    );
    let map = legacy_health_map(&[whole]);
    assert_eq!(
        map["model"].checked_at.as_deref(),
        Some("2026-01-02T03:04:05+00:00")
    );
}

#[test]
fn attach_legacy_health_uses_the_row_model_group() {
    let mut rows = vec![row("model"), row("other")];
    let mut found = check("model", None, "healthy");
    found.response_time_ms = Some(12.5_f64);
    attach_legacy_health(&mut rows, &[found, check("missing", None, "unhealthy")]);
    assert_eq!(rows[0].health_status.as_deref(), Some("healthy"));
    assert_eq!(rows[0].health_response_time, Some(12.5_f64));
    assert_eq!(rows[1].health_status, None);
}

#[test]
fn snapshot_map_takes_the_last_row_per_model_name() {
    let first = check("model", None, "healthy");
    let second = check("model", Some("dep"), "unhealthy");
    let map = snapshot_map(&[first, second]);
    assert_eq!(map.len(), 1);
    assert_eq!(map["model"].status.as_deref(), Some("unhealthy"));
}

#[test]
fn with_health_without_a_snapshot_keeps_the_row() {
    let plain = row("model");
    let kept = with_health(plain.clone(), None);
    assert_eq!(kept, plain);
    let snapshot = HealthSnapshot {
        status: Some(String::from("healthy")),
        response_time_ms: Some(1.5_f64),
        checked_at: Some(String::from("2026-01-02T03:04:05+00:00")),
    };
    let updated = with_health(plain, Some(&snapshot));
    assert_eq!(updated.health_status.as_deref(), Some("healthy"));
    assert_eq!(updated.health_response_time, Some(1.5_f64));
    assert_eq!(
        updated.health_checked_at.as_deref(),
        Some("2026-01-02T03:04:05+00:00")
    );
}

#[tokio::test]
async fn enricher_attaches_a_snapshot_to_its_page() {
    let port: Arc<dyn HealthSnapshots> = Arc::new(health(&[check("model", None, "healthy")]));
    let enricher = health_enricher(port);
    let rows = enricher(vec![row("model"), row("other")]).await;
    assert_eq!(rows[0].health_status.as_deref(), Some("healthy"));
    assert_eq!(rows[1].health_status, None);
}

#[tokio::test]
async fn enricher_asks_only_for_the_page_names() {
    let source = health(&[check("third", None, "healthy")]);
    let calls = Arc::clone(&source.calls);
    let port: Arc<dyn HealthSnapshots> = Arc::new(source);
    let enricher = health_enricher(port);
    let rows = enricher(vec![row("model"), row("other")]).await;
    assert_eq!(
        *calls.lock().expect("the call log"),
        vec![names(&["model", "other"])]
    );
    assert!(rows.iter().all(|entry| entry.health_status.is_none()));
}

#[tokio::test]
async fn enricher_keeps_the_page_when_the_store_has_no_row() {
    let port: Arc<dyn HealthSnapshots> = Arc::new(health(&[]));
    let enricher = health_enricher(port);
    let rows = enricher(vec![row("model")]).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].health_status, None);
}

#[test]
fn list_spec_matches_the_source_definition() {
    let spec = list_spec().validate().expect("the spec is valid");
    assert_eq!(spec.resource, "model groups");
    assert_eq!(spec.sortable.len(), 9);
    assert!(spec.sortable.contains("input_cost_per_token"));
    assert!(spec.searchable.contains("model_group"));
    assert_eq!(spec.default_page_size, 50);
    assert_eq!(spec.max_page_size, 100);
    assert_eq!(spec.tiebreaker, "model_group");
    let mode = &spec.filters["mode"];
    assert_eq!(mode.value_type, FilterType::Text);
    assert_eq!(
        mode.ops,
        BTreeSet::from([FilterOp::Compare(ComparisonOp::Eq), FilterOp::In])
    );
    assert_eq!(
        spec.filters["providers"].ops,
        BTreeSet::from([FilterOp::Compare(ComparisonOp::Contains), FilterOp::In])
    );
    assert_eq!(spec.filters["features"].ops, BTreeSet::from([FilterOp::In]));
}

#[test]
fn facet_names_map_to_cells() {
    assert_eq!(facet_field("providers"), Some("providers"));
    assert_eq!(facet_field("modes"), Some("mode"));
    assert_eq!(facet_field("features"), Some("features"));
    assert_eq!(facet_field("others"), None);
}

#[test]
fn problems_carry_the_source_documents() {
    let absent = hub_problem(HubProblem::NoRouter);
    assert_eq!(absent.r#type, "urn:litellm:error:no-llm-router");
    assert_eq!(absent.title, "No models configured");
    assert_eq!(absent.status, 400);
    assert_eq!(absent.detail, "No models configured on proxy");
    assert_eq!(absent.allowed, None);
    let failed = hub_problem(HubProblem::Internal {
        detail: FACET_FAILURE_DETAIL,
    });
    assert_eq!(failed.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(failed.title, "Internal server error");
    assert_eq!(failed.status, 500);
    assert_eq!(failed.detail, "Failed to list public model group values.");
}

#[tokio::test]
async fn legacy_route_without_a_router_answers_the_http_exception_body() {
    let response = legacy_model_hub(State(state(None, Some(names(&["a"])), None))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(content_type(&response), "application/json");
    assert_eq!(
        text_of(response).await,
        r#"{"detail":"No models configured on proxy"}"#
    );
}

#[tokio::test]
async fn legacy_route_lists_published_groups_in_public_order() {
    let source = catalog(&[("a", Some(group("a"))), ("b", None)]);
    let mut found = check("a", None, "healthy");
    found.response_time_ms = Some(4.5_f64);
    found.checked_at = Some(stamp());
    let snapshots = health(&[found]);
    let calls = Arc::clone(&snapshots.calls);
    let response = legacy_model_hub(State(state(
        Some(source),
        Some(names(&["b", "a"])),
        Some(snapshots),
    )))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let rows = rows_of(&text_of(response).await);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].model_group, "b");
    assert_eq!(rows[1].model_group, "a");
    assert_eq!(rows[1].health_status.as_deref(), Some("healthy"));
    assert_eq!(rows[1].health_response_time, Some(4.5_f64));
    assert_eq!(
        rows[1].health_checked_at.as_deref(),
        Some("2026-01-02T03:04:05.123000+00:00")
    );
    assert_eq!(rows[0].health_status, None);
    assert_eq!(
        *calls.lock().expect("the call log"),
        vec![Vec::<String>::new()]
    );
}

#[tokio::test]
async fn legacy_route_serves_the_group_flags_on_the_wire() {
    let info = ModelGroupInfo {
        providers: names(&["openai"]),
        supports_fast_mode: true,
        ..group("a")
    };
    let response = legacy_model_hub(State(state(
        Some(catalog(&[("a", Some(info))])),
        Some(names(&["a"])),
        None,
    )))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let rows = rows_of(&text_of(response).await);
    assert_eq!(rows[0].providers, names(&["openai"]));
    assert_eq!(rows[0].mode.as_deref(), Some("chat"));
    assert!(rows[0].is_public_model_group);
    assert!(rows[0].supports_fast_mode);
}

#[tokio::test]
async fn legacy_route_keeps_rows_without_health_when_the_store_has_no_row() {
    let source = catalog(&[("a", Some(group("a")))]);
    let response = legacy_model_hub(State(state(
        Some(source),
        Some(names(&["a"])),
        Some(health(&[])),
    )))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let rows = rows_of(&text_of(response).await);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].health_status, None);
}

#[tokio::test]
async fn legacy_route_fetches_health_without_published_groups() {
    let source = health(&[]);
    let calls = Arc::clone(&source.calls);
    let response = legacy_model_hub(State(state(Some(catalog(&[])), None, Some(source)))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text_of(response).await, "[]");
    assert_eq!(
        *calls.lock().expect("the call log"),
        vec![Vec::<String>::new()]
    );
}

#[tokio::test]
async fn legacy_route_answers_a_catalog_failure_with_a_problem() {
    let response = legacy_model_hub(State(state(
        Some(failing_catalog()),
        Some(names(&["a"])),
        None,
    )))
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type(&response), "application/problem+json");
    let problem: ProblemDetail = decoded(&text_of(response).await);
    assert_eq!(problem.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.detail, LIST_FAILURE_DETAIL);
}

#[tokio::test]
async fn hub_routes_see_a_router_installed_after_the_state_is_built() {
    let slot = Arc::new(InstalledRouter(Mutex::new(None)));
    let source = Arc::clone(&slot);
    let hub = ModelHubState {
        catalog: source,
        public_model_groups: Arc::new(Groups {
            groups: Some(names(&["a"])),
        }),
        health: None,
    };
    let before = legacy_model_hub(State(hub.clone())).await;
    assert_eq!(before.status(), StatusCode::BAD_REQUEST);
    let listed = model_hub_list(State(hub.clone()), RawQuery(None)).await;
    assert_eq!(listed.status(), StatusCode::BAD_REQUEST);
    let installed: Arc<dyn ModelGroupCatalog> = Arc::new(catalog(&[("a", Some(group("a")))]));
    *slot.0.lock().expect("the router slot") = Some(installed);
    let after = legacy_model_hub(State(hub.clone())).await;
    assert_eq!(after.status(), StatusCode::OK);
    assert_eq!(rows_of(&text_of(after).await).len(), 1);
    let page = model_hub_list(State(hub), RawQuery(None)).await;
    assert_eq!(page.status(), StatusCode::OK);
}

#[tokio::test]
async fn v1_list_answers_the_default_page() {
    let source = catalog(&[("a", Some(group("a"))), ("b", None)]);
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["b", "a"])), None)),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listed = listed_of(&text_of(response).await);
    assert_eq!(listed.data.len(), 2);
    assert_eq!(listed.data[0].model_group, "a");
    assert_eq!(listed.meta.total_count, 2);
    assert_eq!(listed.meta.page, 1);
    assert_eq!(listed.meta.page_size, 50);
    assert_eq!(listed.meta.total_pages, 1);
    assert_eq!(listed.links.self_link, "/public/v1/model_hub?page=1");
    assert_eq!(listed.links.prev, None);
    assert_eq!(listed.links.next, None);
}

#[tokio::test]
async fn v1_list_without_a_router_is_a_problem() {
    let response = model_hub_list(State(state(None, None, None)), RawQuery(None)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(content_type(&response), "application/problem+json");
    let problem: ProblemDetail = decoded(&text_of(response).await);
    assert_eq!(problem.r#type, "urn:litellm:error:no-llm-router");
    assert_eq!(problem.title, "No models configured");
    assert_eq!(problem.status, 400);
    assert_eq!(problem.allowed, None);
}

#[tokio::test]
async fn v1_list_keeps_rows_without_health_when_the_store_has_no_row() {
    let source = catalog(&[("a", Some(group("a")))]);
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["a"])), Some(health(&[])))),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listed = listed_of(&text_of(response).await);
    assert_eq!(listed.data.len(), 1);
    assert_eq!(listed.data[0].health_status, None);
}

#[tokio::test]
async fn v1_list_answers_a_catalog_failure_with_a_problem() {
    let response = model_hub_list(
        State(state(Some(failing_catalog()), Some(names(&["a"])), None)),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let problem: ProblemDetail = decoded(&text_of(response).await);
    assert_eq!(problem.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.detail, "Failed to list public model groups.");
}

#[tokio::test]
async fn v1_list_answers_an_unsupported_filter_operator() {
    let source = catalog(&[("a", Some(group("a")))]);
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["a"])), None)),
        RawQuery(Some(String::from("filter[mode][gte]=chat"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem: ProblemDetail = decoded(&text_of(response).await);
    assert_eq!(
        problem.r#type,
        "urn:litellm:error:unsupported-filter-operator"
    );
    assert_eq!(problem.allowed, Some(names(&["eq", "in"])));
}

#[tokio::test]
async fn v1_list_answers_an_unsupported_sort_field() {
    let source = catalog(&[("a", Some(group("a")))]);
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["a"])), None)),
        RawQuery(Some(String::from("sort=bogus"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem: ProblemDetail = decoded(&text_of(response).await);
    assert_eq!(problem.r#type, "urn:litellm:error:invalid-sort-field");
    assert_eq!(problem.title, "Invalid sort field");
    assert_eq!(problem.detail, "Cannot sort model groups by: bogus.");
    assert_eq!(
        problem.allowed,
        Some(names(&[
            "input_cost_per_token",
            "max_input_tokens",
            "max_output_tokens",
            "mode",
            "model_group",
            "output_cost_per_token",
            "providers",
            "rpm",
            "tpm",
        ]))
    );
}

#[tokio::test]
async fn v1_list_filters_by_provider_and_mode() {
    let chat = ModelGroupInfo {
        providers: names(&["openai"]),
        ..group("a")
    };
    let other = ModelGroupInfo {
        providers: names(&["anthropic"]),
        ..group("b")
    };
    let embedding = ModelGroupInfo {
        providers: names(&["openai"]),
        mode: Some(String::from("embedding")),
        ..group("c")
    };
    let source = catalog(&[
        ("a", Some(chat)),
        ("b", Some(other)),
        ("c", Some(embedding)),
    ]);
    let query = String::from("filter[providers][contains]=OPEN&filter[mode][in]=chat");
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["a", "b", "c"])), None)),
        RawQuery(Some(query)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listed = listed_of(&text_of(response).await);
    let listed_names: Vec<&str> = listed
        .data
        .iter()
        .map(|entry| entry.model_group.as_str())
        .collect();
    assert_eq!(listed_names, ["a"]);
}

#[tokio::test]
async fn v1_list_matches_any_selected_feature() {
    let vision = ModelGroupInfo {
        capabilities: BTreeSet::from([Capability::Vision]),
        ..group("a")
    };
    let fast = ModelGroupInfo {
        supports_fast_mode: true,
        ..group("b")
    };
    let plain = group("c");
    let source = catalog(&[("a", Some(vision)), ("b", Some(fast)), ("c", Some(plain))]);
    let query = String::from("filter[features][in]=vision,fast_mode");
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["a", "b", "c"])), None)),
        RawQuery(Some(query)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listed = listed_of(&text_of(response).await);
    let listed_names: Vec<&str> = listed
        .data
        .iter()
        .map(|entry| entry.model_group.as_str())
        .collect();
    assert_eq!(listed_names, ["a", "b"]);
}

#[tokio::test]
async fn v1_list_sorts_by_cost_with_absent_prices_last() {
    let pricey = ModelGroupInfo {
        input_cost_per_token: Some(rust_decimal::Decimal::new(2, 5)),
        ..group("zeta")
    };
    let cheap = ModelGroupInfo {
        input_cost_per_token: Some(rust_decimal::Decimal::new(5, 6)),
        ..group("alpha")
    };
    let free = group("mu");
    let source = catalog(&[
        ("zeta", Some(pricey)),
        ("alpha", Some(cheap)),
        ("mu", Some(free)),
    ]);
    let response = model_hub_list(
        State(state(
            Some(source),
            Some(names(&["alpha", "mu", "zeta"])),
            None,
        )),
        RawQuery(Some(String::from("sort=-input_cost_per_token"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listed = listed_of(&text_of(response).await);
    let listed_names: Vec<&str> = listed
        .data
        .iter()
        .map(|entry| entry.model_group.as_str())
        .collect();
    assert_eq!(listed_names, ["zeta", "alpha", "mu"]);
}

#[tokio::test]
async fn v1_list_pages_with_the_tiebreaker_links() {
    let source = catalog(&[("a", None), ("b", None), ("c", None)]);
    let response = model_hub_list(
        State(state(Some(source), Some(names(&["c", "b", "a"])), None)),
        RawQuery(Some(String::from("page=2&page_size=2"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listed = listed_of(&text_of(response).await);
    let listed_names: Vec<&str> = listed
        .data
        .iter()
        .map(|entry| entry.model_group.as_str())
        .collect();
    assert_eq!(listed_names, ["c"]);
    assert_eq!(listed.meta.page, 2);
    assert_eq!(listed.meta.total_pages, 2);
    assert_eq!(
        listed.links.prev,
        Some(String::from("/public/v1/model_hub?page_size=2&page=1"))
    );
    assert_eq!(listed.links.next, None);
}

#[tokio::test]
async fn v1_facet_lists_the_distinct_values() {
    let first = ModelGroupInfo {
        providers: names(&["openai"]),
        ..group("a")
    };
    let second = ModelGroupInfo {
        providers: names(&["anthropic"]),
        ..group("b")
    };
    let source = catalog(&[("a", Some(first)), ("b", Some(second))]);
    let response = model_hub_facet(
        State(state(Some(source), Some(names(&["a", "b"])), None)),
        Path(String::from("providers")),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let facet: FacetListResponse = decoded(&text_of(response).await);
    assert_eq!(facet.data, names(&["anthropic", "openai"]));
    assert_eq!(
        facet.links.self_link,
        "/public/v1/model_hub/providers?page=1"
    );
}

#[tokio::test]
async fn v1_facet_applies_the_same_filters_as_the_list() {
    let chat = ModelGroupInfo {
        mode: Some(String::from("chat")),
        ..group("a")
    };
    let embedding = ModelGroupInfo {
        mode: Some(String::from("embedding")),
        ..group("b")
    };
    let source = catalog(&[("a", Some(chat)), ("b", Some(embedding))]);
    let response = model_hub_facet(
        State(state(Some(source), Some(names(&["a", "b"])), None)),
        Path(String::from("modes")),
        RawQuery(Some(String::from("filter[mode][in]=embedding"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let facet: FacetListResponse = decoded(&text_of(response).await);
    assert_eq!(facet.data, names(&["embedding"]));
}

#[tokio::test]
async fn v1_facet_rejects_an_unknown_name() {
    let response = model_hub_facet(
        State(state(None, None, None)),
        Path(String::from("bogus")),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(content_type(&response), "application/json");
    let body: ValidationBody = decoded(&text_of(response).await);
    assert_eq!(body.detail.len(), 1);
    assert_eq!(body.detail[0].r#type, "literal_error");
    assert_eq!(body.detail[0].loc, ["path", "facet"]);
    assert_eq!(
        body.detail[0].msg,
        "Input should be 'providers', 'modes' or 'features'"
    );
}

#[tokio::test]
async fn v1_facet_never_fetches_health() {
    let source = catalog(&[("a", Some(group("a")))]);
    let snapshots = health(&[check("a", None, "healthy")]);
    let calls = Arc::clone(&snapshots.calls);
    let response = model_hub_facet(
        State(state(Some(source), Some(names(&["a"])), Some(snapshots))),
        Path(String::from("modes")),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let facet: FacetListResponse = decoded(&text_of(response).await);
    assert_eq!(facet.data, names(&["chat"]));
    assert!(calls.lock().expect("the call log").is_empty());
}

#[tokio::test]
async fn v1_facet_answers_a_catalog_failure_with_a_problem() {
    let response = model_hub_facet(
        State(state(Some(failing_catalog()), Some(names(&["a"])), None)),
        Path(String::from("providers")),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let problem: ProblemDetail = decoded(&text_of(response).await);
    assert_eq!(problem.detail, "Failed to list public model group values.");
}
