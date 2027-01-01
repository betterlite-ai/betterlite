#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_deprecation::types::ModelDeprecationResponse;
use betterlite_server_management::model_listing::access::{AccessLookups as _, TeamListing};
use betterlite_server_management::model_management::ports::GroupInfoPorts as _;
use betterlite_server_mcp::agent_endpoints::agent_models::AgentModelRows;
use betterlite_server_mcp::agent_endpoints::agent_reads::access::{
    AgentAccessPolicy, AgentRegistryAccess,
};
use rstest::rstest;
use tower::ServiceExt as _;

use super::access::RouteAccess;
use super::ports::RoutePorts;
use super::routes;
use super::state::RouteState;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::auth_context::testing::caller_through_key_stage;
use crate::routes::tests::{ReplicaPair, empty_config, snapshot_over, state_for, state_over};
use crate::state::ServerState;

const CONFIG: &str = "
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini}
";

const WILDCARD_CONFIG: &str = "
model_list:
  - model_name: gpt-4o
    litellm_params: {model: openai/gpt-4o, api_key: sk-openai}
  - model_name: 'cerebras/*'
    litellm_params: {model: 'cerebras/*', api_key: sk-cerebras}
";

const SECRET: &str = "sk-live-secret";

// The config file loaded, with no router in the handle yet, as a proxy before its first install.
fn loaded_state(source: &str) -> Arc<ServerState> {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(source).expect("config");
    state_for(&config)
}

// The routes build no router, so the config one goes in the handle the way startup installs it.
fn with_config_router(state: Arc<ServerState>) -> Arc<ServerState> {
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .expect("the config router builds");
    assert!(installed);
    state
}

// The router a database sync installs: the config deployments plus one stored row the config file lacks.
fn stored_router(config: &Config) -> ProxyRouter {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    params.insert("api_key".to_owned(), Json::Text(SECRET.to_owned()));
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text("stored-id".to_owned()));
    info.insert(
        "deprecation_date".to_owned(),
        Json::Text("2020-01-01".to_owned()),
    );
    parts.entries.push(ModelEntry {
        model_name: "stored".to_owned(),
        litellm_params: params,
        model_info: info,
        extra: JsonObject::new(),
    });
    ProxyRouter::build(parts).expect("the stored router builds")
}

struct FakeAccess {
    resolver_fails: bool,
}

#[async_trait]
impl AgentAccessPolicy for FakeAccess {
    async fn accessible(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<PolicyAgent>, AgentAccessError> {
        Ok(Vec::new())
    }

    async fn allowed(
        &self,
        _agent_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        Ok(false)
    }

    async fn resolved(&self, _auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        if self.resolver_fails {
            return Err(AgentAccessError::Rejected {
                status: 500,
                detail: String::from("the resolver failed"),
            });
        }
        Ok(AgentAccess::Restricted(BTreeSet::from([String::from(
            "agent-1",
        )])))
    }
}

struct FakeRegistry;

impl AgentRegistryAccess for FakeRegistry {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        BTreeSet::from([String::from(agent_id)])
    }

    fn get_agent_by_id(&self, agent_id: &str) -> Option<PolicyAgent> {
        if agent_id != "agent-1" {
            return None;
        }
        serde_json::from_str(
            r#"{"agent_id":"agent-1","agent_name":"planner","agent_card_params":{}}"#,
        )
        .ok()
    }
}

fn agent_sources(resolver_fails: bool) -> AgentModelRows {
    AgentModelRows {
        access: Arc::new(FakeAccess { resolver_fails }),
        registry: Arc::new(FakeRegistry),
    }
}

fn field<'row>(row: &'row Json, name: &str) -> Option<&'row Json> {
    let Json::Object(fields) = row else {
        panic!("row object");
    };
    fields.get(name)
}

fn text(row: &Json, name: &str) -> String {
    let Some(Json::Text(value)) = field(row, name) else {
        panic!("{name} text");
    };
    value.clone()
}

fn rows<'body>(body: &'body Json, list: &str) -> &'body [Json] {
    let Json::Object(fields) = body else {
        panic!("body object");
    };
    let Some(Json::List(rows)) = fields.get(list) else {
        panic!("{list} list");
    };
    rows
}

fn names(body: &Json) -> Vec<String> {
    rows(body, "data")
        .iter()
        .map(|row| text(row, "model_group"))
        .collect()
}

// the groups _get_model_group_info marks is_public_model_group
fn public_names(bytes: &Bytes) -> Vec<String> {
    let body: Json = serde_json::from_slice(bytes).expect("json body");
    let public = rows(&body, "data")
        .iter()
        .filter(|row| field(row, "is_public_model_group") == Some(&Json::Bool(true)));
    public.map(|row| text(row, "model_group")).collect()
}

async fn send(
    app: Router,
    caller: Option<&AuthContext>,
    uri: &str,
    agents: Option<AgentModelRows>,
) -> (StatusCode, Bytes) {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    if let Some(sources) = agents {
        request.extensions_mut().insert(sources);
    }
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes)
}

async fn call_with_agents(
    state: &Arc<ServerState>,
    caller: Option<&AuthContext>,
    uri: &str,
    agents: Option<AgentModelRows>,
) -> (StatusCode, Json) {
    let (status, bytes) = send(routes(state), caller, uri, agents).await;
    (status, serde_json::from_slice(&bytes).expect("json body"))
}

fn group_names(bytes: &Bytes) -> Vec<String> {
    names(&serde_json::from_slice(bytes).expect("json body"))
}

fn stored_dates(bytes: &Bytes) -> Vec<String> {
    let report: ModelDeprecationResponse =
        serde_json::from_slice(bytes).expect("the deprecation body");
    report
        .deprecated
        .iter()
        .filter(|info| info.model_name == "stored")
        .map(|info| info.deprecation_date.to_string())
        .collect()
}

#[tokio::test]
async fn group_reads_release_the_session_and_recheck_health_between_grants() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_AccessGroupTable"
               (access_group_id, access_group_name, access_model_names)
           VALUES ('one', 'First', ARRAY['SIDE-first']), ('two', 'Second', ARRAY['SIDE-second'])"#,
    )
    .await;
    let server = state_over(&empty_config(), Some(pair.stores.clone()));
    let state = RouteState::from_state(&server);
    let access = RouteAccess { state: &state };
    let ids = ["missing".to_owned(), "one".to_owned(), "two".to_owned()];
    let models = access
        .models_for_groups(&ids, |group| {
            if group.access_group_id == "one" {
                let reader = pair.stores.reader.pool.as_ref().unwrap().status();
                assert_eq!(reader.available, reader.size);
                pair.degrade();
            }
            true
        })
        .await;
    assert_eq!(models, ["replica-first", "writer-second"]);
    pair.close().await;
}

#[tokio::test]
async fn model_grants_and_agent_ceiling_follow_replica_availability() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_AccessGroupTable"
               (access_group_id, access_group_name, access_model_names, assigned_team_ids)
           VALUES ('group', 'Readers', ARRAY['SIDE-model'], ARRAY['team']);
           INSERT INTO "LiteLLM_AgentsTable"
               (agent_id, agent_name, agent_card_params, created_by, updated_by, access_group_ids)
           VALUES ('SIDE-bot', 'bot', '{}', 'seed', 'seed', ARRAY['group'])"#,
    )
    .await;
    let server = state_over(&empty_config(), Some(pair.stores.clone()));
    let state = RouteState::from_state(&server);
    let access = RouteAccess { state: &state };
    let fields = serde_json::from_str(r#"{"access_group_ids":["group"]}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let team = TeamListing {
        team_id: "team".to_owned(),
        models: Vec::new(),
        access_group_ids: vec!["group".to_owned()],
    };
    assert_grants(&access, &key, &team, "replica").await;
    pair.degrade();
    assert_grants(&access, &key, &team, "writer").await;
    pair.close().await;
}

async fn assert_grants(
    access: &RouteAccess<'_>,
    key: &UserAPIKeyAuth,
    team: &TeamListing,
    side: &str,
) {
    let expected = [format!("{side}-model")];
    assert_eq!(access.team_access_group_models(Some(team)).await, expected);
    assert_eq!(
        access.key_access_group_models(key, Some(team)).await,
        expected
    );
    assert!(access.key_access_group_models(key, None).await.is_empty());
    let ceiling = access.agent_ceiling(&format!("{side}-bot")).await;
    assert_eq!(ceiling, Some(BTreeSet::from(expected)));
}

#[tokio::test]
async fn agent_rows_append_after_the_model_group_filter() {
    let state = with_config_router(loaded_state(CONFIG));
    let master = master_caller();
    let (status, body) = call_with_agents(
        &state,
        Some(&master),
        "/model_group/info?model_group=first",
        Some(agent_sources(false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body), vec!["first", "a2a/planner"]);
    let (missing_status, missing_body) = call_with_agents(
        &state,
        Some(&master),
        "/model_group/info?model_group=missing",
        Some(agent_sources(false)),
    )
    .await;
    assert_eq!(missing_status, StatusCode::OK);
    assert_eq!(names(&missing_body), vec!["a2a/planner"]);
    let (failed_status, failed_body) = call_with_agents(
        &state,
        Some(&master),
        "/model_group/info?model_group=first",
        Some(agent_sources(true)),
    )
    .await;
    assert_eq!(failed_status, StatusCode::OK);
    assert_eq!(names(&failed_body), vec!["first"]);
}

#[tokio::test]
async fn db_override_public_model_groups() {
    let state = with_config_router(loaded_state(CONFIG));
    let app = routes(&state);
    let master = master_caller();
    let (_status, configured) = send(app.clone(), Some(&master), "/model_group/info", None).await;
    assert!(public_names(&configured).is_empty());
    state.shared.config_sync.runtime_overrides.set(
        "public_model_groups",
        JsonValue::Array(vec![JsonValue::String("second".to_owned())]),
    );
    let (status, stored) = send(app, Some(&master), "/model_group/info", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        public_names(&stored),
        vec!["second"],
        "the next request reads the stored list over the config one"
    );
}

fn deprecated_names(bytes: &Bytes) -> Vec<String> {
    let body: Json = serde_json::from_slice(bytes).expect("json body");
    rows(&body, "upcoming")
        .iter()
        .map(|row| text(row, "model_name"))
        .collect()
}

#[tokio::test]
async fn model_management_follows_a_swapped_cost_map() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: retiring\n    litellm_params: {model: openai/retiring-model}\n")
    .expect("config");
    let state = with_config_router(state_for(&config));
    let app = routes(&state);
    let master = master_caller();
    let (_status, before) = send(app.clone(), Some(&master), "/model/deprecations", None).await;
    assert!(deprecated_names(&before).is_empty());
    state.shared.model_cost.store(snapshot_over(
        r#"{"retiring-model": {"litellm_provider": "openai", "deprecation_date": "2999-01-01"}}"#,
    ));
    let (status, after) = send(app, Some(&master), "/model/deprecations", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deprecated_names(&after), vec!["retiring"]);
}

// A deployment only the installed router holds is listed and dated, as LiteLLM's llm_router after a database sync.
#[tokio::test]
async fn live_router_lists_and_dates_a_stored_deployment() {
    let state = loaded_state(CONFIG);
    assert!(state.shared.router.install(stored_router(&state.config)));
    let master = master_caller();
    let (status, groups) = send(routes(&state), Some(&master), "/model_group/info", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(group_names(&groups), vec!["first", "second", "stored"]);
    let (dated_status, dated) =
        send(routes(&state), Some(&master), "/model/deprecations", None).await;
    assert_eq!(dated_status, StatusCode::OK);
    assert_eq!(stored_dates(&dated), vec!["2020-01-01"]);
}

// LiteLLM answers {"data": []} before the agent rows when llm_router is None or lists no model, whatever the config file says.
#[rstest]
#[case::no_router(false)]
#[case::router_without_deployments(true)]
#[tokio::test]
async fn live_router_absent_or_empty_answers_no_groups(#[case] install_empty: bool) {
    let state = loaded_state(CONFIG);
    if install_empty {
        let parts = RouterParts::from_config(&empty_config(), false, RouterConstruction::default());
        let empty = ProxyRouter::build(parts).expect("the empty router builds");
        assert!(state.shared.router.install(empty));
    }
    let (status, body) = call_with_agents(
        &state,
        Some(&master_caller()),
        "/model_group/info",
        Some(agent_sources(false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body), Vec::<String>::new());
}

// The routes read the handle per request, so a router installed after they were built answers the next call.
#[tokio::test]
async fn live_router_installed_after_mount_answers_the_next_request() {
    let state = loaded_state(CONFIG);
    let app = routes(&state);
    let master = master_caller();
    let (_, groups_before) = send(app.clone(), Some(&master), "/model_group/info", None).await;
    let (_, dated_before) = send(app.clone(), Some(&master), "/model/deprecations", None).await;
    assert_eq!(group_names(&groups_before), Vec::<String>::new());
    assert_eq!(stored_dates(&dated_before), Vec::<String>::new());
    assert!(state.shared.router.install(stored_router(&state.config)));
    let (_, groups_after) = send(app.clone(), Some(&master), "/model_group/info", None).await;
    let (_, dated_after) = send(app, Some(&master), "/model/deprecations", None).await;
    assert_eq!(
        group_names(&groups_after),
        vec!["first", "second", "stored"]
    );
    assert_eq!(stored_dates(&dated_after), vec!["2020-01-01"]);
}

// The live router keeps the resolved api_key the old copy stripped, and no group or deprecation field reads it.
#[rstest]
#[case::group_info("/model_group/info")]
#[case::one_group("/model_group/info?model_group=stored")]
#[case::deprecations("/model/deprecations")]
#[case::v1_deprecations("/v1/model/deprecations")]
#[tokio::test]
async fn live_router_bodies_never_carry_the_api_key(#[case] uri: &str) {
    let state = loaded_state(CONFIG);
    assert!(state.shared.router.install(stored_router(&state.config)));
    let (status, bytes) = send(routes(&state), Some(&master_caller()), uri, None).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(bytes.to_vec()).expect("a utf-8 body");
    assert!(text.contains("stored"));
    assert!(!text.contains(SECRET));
}

// Every cerebras model of the bundled cost map, the set LiteLLM's get_known_models_from_wildcard gives cerebras/*.
fn cerebras_models(state: &ServerState) -> BTreeSet<String> {
    let mut sets = ProviderModelSets::default();
    sets.add_known_models(&state.shared.model_cost.load().catalog);
    let models = sets
        .models_by_provider
        .remove("cerebras")
        .expect("the bundled cost map lists cerebras models");
    assert!(!models.is_empty());
    models
}

// The providers of the body's only row.
fn only_row_providers(body: &Json) -> Vec<String> {
    let Json::Object(fields) = body else {
        panic!("body object");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    let [Json::Object(row)] = rows.as_slice() else {
        panic!("one row");
    };
    let Some(Json::List(providers)) = row.get("providers") else {
        panic!("providers list");
    };
    providers
        .iter()
        .map(|provider| {
            let Json::Text(name) = provider else {
                panic!("provider text");
            };
            name.clone()
        })
        .collect()
}

// The listing names as a set, after checking that none is listed twice; LiteLLM keeps a provider's models in a set.
fn listed_once(names: &[String]) -> BTreeSet<String> {
    let set: BTreeSet<String> = names.iter().cloned().collect();
    assert_eq!(set.len(), names.len());
    set
}

// The admin listing drops cerebras/* and lists each cerebras model of the cost map after gpt-4o.
#[tokio::test]
async fn wildcard_groups_expand_for_the_master_key() {
    let state = with_config_router(loaded_state(WILDCARD_CONFIG));
    let (status, bytes) = send(
        routes(&state),
        Some(&master_caller()),
        "/model_group/info",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = group_names(&bytes);
    let Some((first, expanded)) = listed.split_first() else {
        panic!("no group listed");
    };
    assert_eq!(first, "gpt-4o");
    // the cost map has no cerebras/* entry, so the set also shows that the wildcard row is gone
    assert_eq!(listed_once(expanded), cerebras_models(&state));
}

// An expanded name answers one row through the cerebras/* deployment, named after the request.
#[tokio::test]
async fn wildcard_groups_answer_one_expanded_name() {
    let state = with_config_router(loaded_state(WILDCARD_CONFIG));
    let (status, body) = call_with_agents(
        &state,
        Some(&master_caller()),
        "/model_group/info?model_group=cerebras/llama3.1-8b",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body), vec!["cerebras/llama3.1-8b"]);
    assert_eq!(only_row_providers(&body), vec!["cerebras"]);
}

// get_available_models_for_user expands a key's cerebras/* grant the same way and lists nothing else.
#[tokio::test]
async fn wildcard_groups_expand_a_key_grant() {
    let state = with_config_router(loaded_state(WILDCARD_CONFIG));
    let caller = caller_through_key_stage(r#"{"models": ["cerebras/*"]}"#);
    let (status, bytes) = send(routes(&state), Some(&caller), "/model_group/info", None).await;
    assert_eq!(status, StatusCode::OK);
    let listed = group_names(&bytes);
    assert_eq!(listed_once(&listed), cerebras_models(&state));
}

#[rstest]
#[case::public(true, Some("public"))]
#[case::legacy(false, None)]
fn team_translation_respects_setting(#[case] enabled: bool, #[case] expected: Option<&str>) {
    let source = format!("{CONFIG}general_settings: {{use_team_public_model_name: {enabled}}}\n");
    let state = loaded_state(&source);
    let reads = RouteState::from_state(&state);
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let first = &mut parts.entries[0];
    first.model_name = "model_name_red_private".to_owned();
    first
        .model_info
        .insert("team_id".to_owned(), Json::Text("red".to_owned()));
    first.model_info.insert(
        "team_public_model_name".to_owned(),
        Json::Text("public".to_owned()),
    );
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let ports = RoutePorts {
        state: &reads,
        router: state.shared.router.get(),
    };
    let names = ports.internal_to_public();
    assert_eq!(
        names.get("model_name_red_private").map(String::as_str),
        expected
    );
}
