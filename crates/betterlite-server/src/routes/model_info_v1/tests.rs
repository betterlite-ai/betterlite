#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::compatible_models::TokenLimits;
use betterlite_router::cooldown_state::health::{HealthSnapshot, HealthState};
use betterlite_router::deployment_model_info::types::DiscoveredDeploymentModelInfo;
use betterlite_server_management::model_info_v1::error::MODEL_LIST_MISSING;
use betterlite_server_management::model_info_v1::pipeline::Effects as _;
use betterlite_server_management::model_team_assignment::json::object_field;
use rstest::rstest;
use serde_json::Number;
use tower::ServiceExt as _;

use super::ports::RouterPorts;
use super::routes;
use super::world::{RequestWorld, World};
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::model_info_search::enrich::RouterSource as _;
use crate::routes::model_info_shared::spec_of_row;
use crate::routes::model_info_shared::tests::{
    STORED_SECRET, install_live_router, install_stored, loaded_state, state_of,
};
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;
use crate::utility_routes::listing::ListingFilters;

const CONFIG: &str = "
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o, api_key: sk-first, timeout: 30, ssl_verify: false, litellm_credential_name: cred-a, default_api_key_tpm_limit: 1000, default_api_key_rpm_limit: 60}
    model_info: {id: id-first, access_groups: [group-a]}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-second}
    model_info: {id: id-second}
router_settings:
  model_group_alias:
    alias-first: first
    hidden-alias: {model: first, hidden: true}
";

const TEAM_CONFIG: &str = "
model_list:
  - model_name: model_name_team-a_internal
    litellm_params: {model: openai/gpt-4o, api_key: sk-team, litellm_credential_name: cred-team, default_api_key_tpm_limit: 1000}
    model_info: {id: id-team-a, team_id: team-a, team_public_model_name: public-model, discoverable: false, base_model: gpt-4o}
";

const GENERATED_CONFIG: &str = "
model_list:
  - model_name: generated
    litellm_params: {model: openai/gpt-4o-mini}
";

const FALSE_FLAGS: [&str; 5] = [
    "allow_client_keepalive_override",
    "use_in_pass_through",
    "use_litellm_proxy",
    "use_xai_oauth",
    "merge_reasoning_content_in_choices",
];

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn false_flags() -> JsonObject {
    FALSE_FLAGS
        .iter()
        .map(|flag| ((*flag).to_owned(), Json::Bool(false)))
        .collect()
}

fn deployment(name: &str, params: &[(&str, &str)], info: &[(&str, &str)]) -> JsonObject {
    let payload = params
        .iter()
        .map(|(key, value)| ((*key).to_owned(), text(value)))
        .collect();
    let metadata = info
        .iter()
        .map(|(key, value)| ((*key).to_owned(), text(value)))
        .collect();
    [
        ("model_name".to_owned(), text(name)),
        ("litellm_params".to_owned(), Json::Object(payload)),
        ("model_info".to_owned(), Json::Object(metadata)),
    ]
    .into_iter()
    .collect()
}

// One request's view, reading the handle once as the handler does.
fn view_of(world: World) -> RequestWorld {
    RequestWorld {
        router: world.routers.get(),
        world: Arc::new(world),
    }
}

fn name_of(row: &Json) -> String {
    match row {
        Json::Object(fields) => match fields.get("model_name") {
            Some(Json::Text(name)) => name.clone(),
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => String::new(),
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            String::new()
        }
    }
}

fn listed_names(body: &Json) -> Vec<String> {
    let Json::Object(fields) = body else {
        panic!("object body");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    rows.iter().map(name_of).collect()
}

fn row_names(rows: &[JsonObject]) -> Vec<String> {
    rows.iter()
        .map(|row| name_of(&Json::Object(row.clone())))
        .collect()
}

fn caller_with_team(team: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("team_id".to_owned(), JsonData::String(team.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn caller_without_grants() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

async fn call(
    state: &Arc<ServerState>,
    caller: Option<&AuthContext>,
    uri: &str,
) -> (StatusCode, Json) {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = routes(state).oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json body"))
}

#[rstest]
#[case::model_info("/model/info")]
#[case::v1("/v1/model/info")]
#[tokio::test]
async fn model_info_answers_both_paths(#[case] path: &str) {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["first", "second", "alias-first"]);
}

// a probe marked id-first unhealthy: healthy_only hides "first", whose only deployment it is, and keeps the alias row
#[rstest]
#[case::healthy_only("/v1/model/info?healthy_only=true", &["second", "alias-first"])]
#[case::every_model("/v1/model/info", &["first", "second", "alias-first"])]
#[tokio::test]
async fn healthy_only_hides_a_model_whose_every_deployment_is_unhealthy(
    #[case] uri: &str,
    #[case] listed: &[&str],
) {
    let state = state_of(CONFIG);
    let verdict = HealthState {
        is_healthy: false,
        timestamp: wall_clock()(),
        reason: String::from("probe failed"),
    };
    let states = HealthSnapshot::from([(String::from("id-first"), verdict)]);
    let runtime = state.token_limits.as_ref().expect("routing runtime");
    runtime
        .health
        .set_states(&states)
        .await
        .expect("health write");
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), listed);
}

#[tokio::test]
async fn listing_keeps_the_credential_name() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/model/info").await;
    assert_eq!(status, StatusCode::OK);
    let Json::Object(fields) = &body else {
        panic!("object body");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    let Some(Json::Object(first)) = rows.first() else {
        panic!("first row");
    };
    let params = object_field(first, "litellm_params").expect("litellm_params object");
    assert_eq!(params.get("litellm_credential_name"), Some(&text("cred-a")));
    assert!(params.get("api_key").is_none());
}

#[tokio::test]
async fn model_info_answers_one_id_and_a_missing_id() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/model/info?litellm_model_id=id-first",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["first"]);
    let (missing_status, missing_body) = call(
        &state,
        Some(&master),
        "/model/info?litellm_model_id=missing",
    )
    .await;
    assert_eq!(missing_status, StatusCode::BAD_REQUEST);
    let Json::Object(fields) = &missing_body else {
        panic!("object body");
    };
    let Some(Json::Object(detail)) = fields.get("detail") else {
        panic!("detail object");
    };
    assert_eq!(
        detail.get("error"),
        Some(&text("Model id = missing not found on litellm proxy"))
    );
}

// The installed router's row: every raw key the config declares and the deployment dump's false defaults.
#[test]
fn world_rows_carry_config_params_and_aliases() {
    let state = state_of(CONFIG);
    let view = view_of(World::new(&state));
    let (rows, aliases) = view.rows().expect("router rows");
    assert_eq!(rows.len(), 2);
    assert_first_row(&rows[0]);
    assert_second_row(&rows[1]);
    // the hidden alias never lists, and the visible one is the target row under the alias name
    assert_eq!(aliases.len(), 1);
    assert_eq!(aliases[0].get("model_name"), Some(&text("alias-first")));
    assert_alias_row(&aliases[0]);
}

fn first_row_parts() -> (JsonObject, JsonObject) {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), text("openai/gpt-4o"));
    params.insert("ssl_verify".to_owned(), Json::Bool(false));
    params.insert("api_key".to_owned(), text("sk-first"));
    params.insert("timeout".to_owned(), Json::Number(Number::from(30_i64)));
    params.insert("litellm_credential_name".to_owned(), text("cred-a"));
    params.insert(
        "default_api_key_tpm_limit".to_owned(),
        Json::Number(Number::from(1000_i64)),
    );
    params.insert(
        "default_api_key_rpm_limit".to_owned(),
        Json::Number(Number::from(60_i64)),
    );
    params.extend(false_flags());
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), text("id-first"));
    info.insert(
        "access_groups".to_owned(),
        Json::List(vec![text("group-a")]),
    );
    info.insert("db_model".to_owned(), Json::Bool(false));
    info.insert("member_auto_router".to_owned(), Json::Bool(false));
    (params, info)
}

fn assert_first_row(row: &JsonObject) {
    let (params, info) = first_row_parts();
    assert_eq!(row.get("model_name"), Some(&text("first")));
    assert_eq!(row.get("litellm_params"), Some(&Json::Object(params)));
    assert_eq!(row.get("model_info"), Some(&Json::Object(info)));
}

fn assert_alias_row(row: &JsonObject) {
    let (params, info) = first_row_parts();
    assert_eq!(row.get("litellm_params"), Some(&Json::Object(params)));
    assert_eq!(row.get("model_info"), Some(&Json::Object(info)));
}

fn assert_second_row(row: &JsonObject) {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), text("openai/gpt-4o-mini"));
    params.insert("api_key".to_owned(), text("sk-second"));
    params.extend(false_flags());
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), text("id-second"));
    info.insert("db_model".to_owned(), Json::Bool(false));
    info.insert("member_auto_router".to_owned(), Json::Bool(false));
    assert_eq!(row.get("litellm_params"), Some(&Json::Object(params)));
    assert_eq!(row.get("model_info"), Some(&Json::Object(info)));
}

// The raw model_info and litellm_params keys RouterParts::from_config leaves out reach the rows through the installed router.
#[test]
fn router_rows_carry_the_section_keys() {
    let state = state_of(TEAM_CONFIG);
    let view = view_of(World::new(&state));
    let (rows, _) = view.rows().expect("router rows");
    assert_eq!(rows.len(), 1);
    let info = object_field(&rows[0], "model_info").expect("model_info object");
    assert_eq!(info.get("id"), Some(&text("id-team-a")));
    assert_eq!(info.get("team_id"), Some(&text("team-a")));
    assert_eq!(
        info.get("team_public_model_name"),
        Some(&text("public-model"))
    );
    assert_eq!(info.get("discoverable"), Some(&Json::Bool(false)));
    assert_eq!(info.get("base_model"), Some(&text("gpt-4o")));
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(false)));
    let params = object_field(&rows[0], "litellm_params").expect("litellm_params object");
    assert_eq!(
        params.get("litellm_credential_name"),
        Some(&text("cred-team"))
    );
    assert_eq!(
        params.get("default_api_key_tpm_limit"),
        Some(&Json::Number(Number::from(1000_i64)))
    );
}

#[tokio::test]
async fn team_public_name_is_translated() {
    let state = state_of(TEAM_CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/model/info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["public-model"]);
    let Json::Object(fields) = &body else {
        panic!("object body");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    let Some(Json::Object(row)) = rows.first() else {
        panic!("first row");
    };
    let info = object_field(row, "model_info").expect("model_info object");
    assert_eq!(
        info.get("team_public_model_name"),
        Some(&text("public-model"))
    );
    assert_eq!(info.get("team_id"), Some(&text("team-a")));
}

// A model_list entry without a declared id gets LiteLLM's generated SHA-256 id.
#[test]
fn router_rows_generate_missing_ids() {
    let state = state_of(GENERATED_CONFIG);
    let view = view_of(World::new(&state));
    let (rows, _) = view.rows().expect("router rows");
    let info = object_field(&rows[0], "model_info").expect("model_info object");
    let Some(Json::Text(id)) = info.get("id") else {
        panic!("generated id text");
    };
    assert_eq!(id.len(), 64);
    assert!(id.chars().all(|character| character.is_ascii_hexdigit()));
}

#[tokio::test]
async fn enrich_uses_the_router_model_info() {
    let state = state_of(CONFIG);
    let view = view_of(World::new(&state));
    let row = deployment(
        "first",
        &[
            ("model", "openai/gpt-4o-mini"),
            ("api_key", "sk-enriched"),
            ("litellm_credential_name", "cred-a"),
        ],
        &[("id", "id-first")],
    );
    let enriched = view.enrich(row).await.expect("enriched");
    let info = object_field(&enriched, "model_info").expect("model_info object");
    assert!(matches!(
        info.get("input_cost_per_token"),
        Some(Json::Number(_))
    ));
    let Some(Json::List(parameters)) = info.get("supported_openai_params") else {
        panic!("supported_openai_params list");
    };
    assert!(
        parameters
            .iter()
            .any(|parameter| matches!(parameter, Json::Text(name) if name == "frequency_penalty"))
    );
    let params = object_field(&enriched, "litellm_params").expect("litellm_params object");
    assert!(params.get("api_key").is_none());
    assert_eq!(params.get("litellm_credential_name"), Some(&text("cred-a")));
}

// B845's discovery read through the route's router port: a stored record answers limits only while the catalog holds its index.
#[test]
fn router_ports_read_the_router_discovery_cache() {
    let state = state_of(CONFIG);
    let router = state.shared.router.get().expect("router");
    let catalog = router.catalog_snapshot();
    let index = catalog.id_index.get("id-first").copied().expect("id index");
    router.discovery.store(
        "id-first",
        DiscoveredDeploymentModelInfo {
            catalog: Arc::clone(&catalog),
            index,
            limits: TokenLimits {
                max_tokens: Some(4321_u64),
                max_input_tokens: None,
                max_output_tokens: None,
            },
        },
    );
    let ports = RouterPorts { router };
    assert_eq!(
        ports
            .discovered_model_info(Some("id-first"))
            .get("max_tokens"),
        Some(&Json::Number(Number::from(4321_u64)))
    );
    assert_eq!(
        ports.discovered_model_info(Some("id-second")),
        JsonObject::new()
    );
    // LiteLLM writes str() of the async client here, an object repr docs/compatibility.md leaves out
    assert_eq!(ports.async_client_name(Some("id-first")), None);
}

#[tokio::test]
async fn scope_returns_rows_without_a_database() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.stores = None;
    let scoped = view_of(world)
        .scope(
            vec![deployment("first", &[("model", "gpt-4o")], &[])],
            &caller_without_grants(),
            false,
        )
        .await
        .expect("scoped");
    assert_eq!(row_names(&scoped), vec!["first"]);
}

// LiteLLM's by-id branch only adds the scope fields after enrichment, so the nulls survive.
#[tokio::test]
async fn scope_keeps_the_enriched_nulls_in_the_answer() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.stores = Some(RoutedStores::writer_only(Arc::new(PostgresStore {
        pool: None,
    })));
    let mut row = deployment(
        "alpha",
        &[("model", "openai/gpt-4o")],
        &[("id", "id-alpha")],
    );
    let Some(Json::Object(info)) = row.get_mut("model_info") else {
        panic!("the fixture row carries model_info");
    };
    info.insert("annotation_cost_per_page".to_owned(), Json::Null);
    let scoped = view_of(world)
        .scope(vec![row], &caller_without_grants(), false)
        .await
        .expect("scoped");
    let answer_info = object_field(&scoped[0], "model_info").expect("model_info object");
    assert_eq!(
        answer_info.get("annotation_cost_per_page"),
        Some(&Json::Null)
    );
    assert_eq!(answer_info.get("direct_access"), Some(&Json::Bool(false)));
}

// The nulls the scope re-dumps are the row's own; a build that replaces one keeps the built value.
#[test]
fn spec_of_row_keeps_a_generated_id_over_a_null_one() {
    let mut row = deployment("alpha", &[("model", "openai/gpt-4o")], &[]);
    let Some(Json::Object(info)) = row.get_mut("model_info") else {
        panic!("the fixture row carries model_info");
    };
    info.insert("id".to_owned(), Json::Null);
    let dumped = spec_of_row(&row).expect("spec").to_json();
    let dumped_info = object_field(&dumped, "model_info").expect("model_info object");
    assert_eq!(dumped_info.get("id"), Some(&Json::Text(String::new())));
}

#[tokio::test]
async fn byok_scope_drops_foreign_teams() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.stores = Some(RoutedStores::writer_only(Arc::new(PostgresStore {
        pool: None,
    })));
    let models = vec![
        deployment("foreign", &[("model", "gpt-4o")], &[("team_id", "team-b")]),
        deployment("own", &[("model", "gpt-4o")], &[("team_id", "team-a")]),
        deployment("unscoped", &[("model", "gpt-4o")], &[]),
    ];
    let view = view_of(world);
    let kept = view
        .without_foreign_byok(models, &caller_with_team("team-a"))
        .await
        .expect("byok rows");
    assert_eq!(row_names(&kept), vec!["own", "unscoped"]);
    assert!(view.database_connected());
}

#[test]
fn database_connected_without_a_store() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.stores = None;
    assert!(!view_of(world).database_connected());
}

#[tokio::test]
async fn hidden_sets_and_callback_visibility() {
    let state = state_of(CONFIG);
    let view = view_of(World::new(&state));
    let caller = caller_without_grants();
    assert!(view.hidden_unhealthy(true).await.unwrap().is_empty());
    assert!(
        view.hidden_by_callbacks(&caller, &["first".to_owned()])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !view
            .row_hidden_by_callbacks(&caller, &deployment("first", &[("model", "gpt-4o")], &[]))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn redact_strips_credentials() {
    let state = state_of(CONFIG);
    let redacted = view_of(World::new(&state))
        .redact(deployment(
            "first",
            &[("model", "gpt-4o"), ("api_key", "sk-secret")],
            &[],
        ))
        .await
        .expect("redacted");
    let params = object_field(&redacted, "litellm_params").expect("litellm_params object");
    assert!(params.get("api_key").is_none());
    assert_eq!(params.get("model"), Some(&text("gpt-4o")));
    assert_eq!(redacted.get("model_name"), Some(&text("first")));
}

#[tokio::test]
async fn filter_by_team_without_authorization_answers_forbidden() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.stores = Some(RoutedStores::writer_only(Arc::new(PostgresStore {
        pool: None,
    })));
    let error = view_of(world)
        .filter_by_team(
            vec![deployment("first", &[("model", "gpt-4o")], &[])],
            "team-a",
            &caller_without_grants(),
        )
        .await
        .expect_err("a caller without user or admin rights");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
}

#[test]
fn spec_of_row_keeps_the_router_row_fields() {
    let mut row = deployment("first", &[("model", "gpt-4o")], &[("id", "id-first")]);
    row.insert("provider".to_owned(), text("openai"));
    let dumped = spec_of_row(&row).expect("spec").to_json();
    assert_eq!(dumped.get("model_name"), Some(&text("first")));
    let info = object_field(&dumped, "model_info").expect("model_info object");
    assert_eq!(info.get("id"), Some(&text("id-first")));
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(false)));
    assert_eq!(dumped.get("provider"), Some(&text("openai")));
}

// A listing callback that keeps every name but the first, the way B8598's registered filters can.
struct HidingFirst;

#[async_trait]
impl ProxyCallback for HidingFirst {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: true,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &'static str {
        "hiding-first"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn filter_listed_models(
        &self,
        _caller: &UserAPIKeyAuth,
        model_names: Vec<String>,
    ) -> Result<Vec<String>, ProxyHookError> {
        Ok(model_names
            .into_iter()
            .filter(|name| name != "first")
            .collect())
    }
}

#[tokio::test]
async fn callback_filters_hide_the_names_they_return() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    let callbacks: Vec<Arc<dyn ProxyCallback>> = vec![Arc::new(HidingFirst)];
    let capabilities = CallbackCapabilities::from_callbacks(&callbacks);
    world.filters = ListingFilters::new(
        Arc::new(capabilities),
        &state.config.sections.deployment_catalog.model_group_alias,
    );
    let caller = caller_without_grants();
    let view = view_of(world);
    let hidden = view
        .hidden_by_callbacks(&caller, &["first".to_owned(), "second".to_owned()])
        .await
        .expect("hidden names");
    assert!(hidden.contains("first"));
    assert!(!hidden.contains("second"));
    assert!(
        view.row_hidden_by_callbacks(&caller, &deployment("first", &[("model", "gpt-4o")], &[]))
            .await
            .expect("row visibility")
    );
}

// A router installed after the routes mounted serves the next request: the view read before it has none, the one after enriches from it.
#[tokio::test]
async fn live_router_model_info_answers_enrichment() {
    let state = loaded_state(CONFIG);
    let world = Arc::new(World::new(&state));
    let row = deployment(
        "first",
        &[("model", "openai/gpt-4o")],
        &[("id", "id-first")],
    );
    let before = RequestWorld {
        router: world.routers.get(),
        world: Arc::clone(&world),
    };
    let missing = before
        .enrich(row.clone())
        .await
        .expect_err("no router before the install");
    assert_eq!(missing.status, StatusCode::INTERNAL_SERVER_ERROR);
    let limit = Json::Number(Number::from(4096_u64));
    install_live_router(&state, &limit);
    let after = RequestWorld {
        router: world.routers.get(),
        world,
    };
    let enriched = after.enrich(row).await.expect("enriched after install");
    let info = object_field(&enriched, "model_info").expect("model_info object");
    assert_eq!(info.get("max_input_tokens"), Some(&limit));
}

fn first_listed(body: &Json) -> &JsonObject {
    let Json::Object(fields) = body else {
        panic!("object body");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    let Some(Json::Object(row)) = rows.first() else {
        panic!("first row");
    };
    row
}

// A deployment only the installed router holds lists on /model/info and answers its litellm_model_id.
#[tokio::test]
async fn live_rows_list_and_find_a_router_only_deployment() {
    let state = loaded_state("");
    let id = install_stored(&state);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/model/info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["stored"]);
    let by_id = format!("/model/info?litellm_model_id={id}");
    let (found_status, found) = call(&state, Some(&master), &by_id).await;
    assert_eq!(found_status, StatusCode::OK);
    assert_eq!(listed_names(&found), vec!["stored"]);
}

// The live router generates a missing id over every litellm_params key, the organization included, and keeps the row's description.
#[tokio::test]
async fn live_rows_carry_the_generated_id_and_description() {
    let state = loaded_state("");
    let id = install_stored(&state);
    let (status, body) = call(&state, Some(&master_caller()), "/model/info").await;
    assert_eq!(status, StatusCode::OK);
    let row = first_listed(&body);
    let info = object_field(row, "model_info").expect("model_info object");
    assert_eq!(info.get("id"), Some(&text(&id)));
    assert_eq!(
        info.get("description"),
        Some(&text("synced from the database"))
    );
    let params = object_field(row, "litellm_params").expect("litellm_params object");
    assert_eq!(params.get("organization"), Some(&text("org-a")));
}

// The live router's rows hold the resolved key, and neither the listing nor the by-id answer shows it.
#[rstest]
#[case::listing(false)]
#[case::by_id(true)]
#[tokio::test]
async fn live_rows_never_carry_the_api_key(#[case] by_id: bool) {
    let state = loaded_state("");
    let id = install_stored(&state);
    let uri = if by_id {
        format!("/model/info?litellm_model_id={id}")
    } else {
        "/model/info".to_owned()
    };
    let (status, body) = call(&state, Some(&master_caller()), &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["stored"]);
    let answer = serde_json::to_string(&body).expect("body text");
    assert!(!answer.contains(STORED_SECRET));
}

// LiteLLM checks llm_model_list first on both branches, and an empty handle is a proxy whose list never loaded.
#[rstest]
#[case::listing("/model/info")]
#[case::by_id("/model/info?litellm_model_id=id-first")]
#[tokio::test]
async fn live_rows_empty_handle_answers_model_list_missing(#[case] uri: &str) {
    let state = loaded_state(CONFIG);
    let (status, body) = call(&state, Some(&master_caller()), uri).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let Json::Object(fields) = &body else {
        panic!("object body");
    };
    let Some(Json::Object(detail)) = fields.get("detail") else {
        panic!("detail object");
    };
    assert_eq!(detail.get("error"), Some(&text(MODEL_LIST_MISSING)));
}
