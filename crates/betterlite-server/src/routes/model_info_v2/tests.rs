#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::types::Config;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog as _;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::compatible_models::TokenLimits;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_model_info::types::DiscoveredDeploymentModelInfo;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server_mcp::agent_endpoints::agent_models::AgentModelRows;
use betterlite_server_mcp::agent_endpoints::agent_reads::access::{
    AgentAccessPolicy, AgentRegistryAccess,
};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::routes;
use super::world::{RequestWorld, World};
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::model_info_search::enrich::RouterSource as _;
use crate::routes::model_info_shared::{build_router, lay_over, prepare_management};
use crate::routes::tests::state_for;
use crate::routes::tool_policy;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CONFIG: &str = "
general_settings:
  master_key: oracle-master
  database_url: postgresql://user:password@127.0.0.1:1/betterlite
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o, api_key: sk-first, litellm_credential_name: cred-a}
    model_info: {id: id-first, access_groups: [group-a]}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-second}
    model_info: {id: id-second}
";

const NO_DB_CONFIG: &str = "
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o}
";

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn fields_of(row: &Json) -> &JsonObject {
    let Json::Object(fields) = row else {
        panic!("row object");
    };
    fields
}

fn object_field<'fields>(fields: &'fields JsonObject, field: &str) -> &'fields JsonObject {
    match fields.get(field) {
        Some(Json::Object(inner)) => inner,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            panic!("{field} object")
        }
    }
}

fn data_rows(body: &JsonObject) -> &[Json] {
    match body.get("data") {
        Some(Json::List(rows)) => rows,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            panic!("data list")
        }
    }
}

fn name_of(row: &Json) -> String {
    let Some(Json::Text(name)) = fields_of(row).get("model_name") else {
        return String::new();
    };
    name.clone()
}

fn names(body: &JsonObject) -> Vec<String> {
    data_rows(body).iter().map(name_of).collect()
}

fn number(body: &JsonObject, key: &str) -> i64 {
    match body.get(key) {
        Some(Json::Number(value)) => value.as_i64().unwrap_or_default(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("{key} number")
        }
    }
}

fn object(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn state_of(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("config");
    state_for(&config)
}

fn key_caller() -> AuthContext {
    let raw = r#"{"principal_type":"human","subject":"user-1","roles":[],"scopes":[],"auth_method":"api_key"}"#;
    let principal: Principal = serde_json::from_str(raw).expect("test principal");
    AuthContext { principal }
}

async fn call(
    state: &Arc<ServerState>,
    caller: Option<&AuthContext>,
    uri: &str,
) -> (StatusCode, Json) {
    call_with_agents(state, caller, uri, None).await
}

async fn call_with_agents(
    state: &Arc<ServerState>,
    caller: Option<&AuthContext>,
    uri: &str,
    agents: Option<AgentModelRows>,
) -> (StatusCode, Json) {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    // the server layers its shared tracker on every request, and the handler takes it from there
    request.extensions_mut().insert(TaskTracker::new());
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    if let Some(sources) = agents {
        request.extensions_mut().insert(sources);
    }
    let response = routes(state).oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json body"))
}

struct FakeAgentAccess {
    resolver_fails: bool,
}

#[async_trait]
impl AgentAccessPolicy for FakeAgentAccess {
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

struct FakeAgentRegistry;

impl AgentRegistryAccess for FakeAgentRegistry {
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
        access: Arc::new(FakeAgentAccess { resolver_fails }),
        registry: Arc::new(FakeAgentRegistry),
    }
}

#[tokio::test]
async fn v2_answers_the_listing() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info").await;
    assert_eq!(status, StatusCode::OK);
    let fields = fields_of(&body);
    assert_eq!(names(fields), vec!["first", "second"]);
    assert_eq!(number(fields, "total_count"), 2);
    assert_eq!(number(fields, "current_page"), 1);
    assert_eq!(number(fields, "total_pages"), 1);
    assert_eq!(number(fields, "size"), 50);
    let rows = data_rows(fields);
    assert_eq!(rows.len(), 2);
    let params = object_field(fields_of(&rows[0]), "litellm_params");
    assert!(params.get("api_key").is_none());
    assert_eq!(params.get("litellm_credential_name"), Some(&text("cred-a")));
    let info = object_field(fields_of(&rows[0]), "model_info");
    assert_eq!(info.get("id"), Some(&text("id-first")));
    assert!(matches!(
        info.get("input_cost_per_token"),
        Some(Json::Number(_))
    ));
}

#[tokio::test]
async fn v2_page_size_and_sort() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/v2/model/info?page=2&size=1&sortBy=model_name&sortOrder=desc",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = fields_of(&body);
    assert_eq!(names(fields), vec!["first"]);
    assert_eq!(number(fields, "total_count"), 2);
    assert_eq!(number(fields, "current_page"), 2);
    assert_eq!(number(fields, "total_pages"), 2);
    assert_eq!(number(fields, "size"), 1);
    let (empty_order_status, empty_order_body) = call(
        &state,
        Some(&master),
        "/v2/model/info?sortBy=model_name&sortOrder=",
    )
    .await;
    assert_eq!(empty_order_status, StatusCode::OK);
    assert_eq!(names(fields_of(&empty_order_body)), vec!["first", "second"]);
}

#[tokio::test]
async fn v2_model_id_bypasses_the_name_filter() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/v2/model/info?modelId=id-second&model=first",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = fields_of(&body);
    assert_eq!(names(fields), vec!["second"]);
    assert_eq!(number(fields, "total_count"), 1);
    let (missing_status, missing_body) =
        call(&state, Some(&master), "/v2/model/info?modelId=missing").await;
    assert_eq!(missing_status, StatusCode::OK);
    let missing_fields = fields_of(&missing_body);
    assert!(names(missing_fields).is_empty());
    assert_eq!(number(missing_fields, "total_count"), 0);
    assert_eq!(number(missing_fields, "total_pages"), 0);
}

#[tokio::test]
async fn v2_search_and_filters() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info?search=first").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(fields_of(&body)), vec!["first"]);
    assert_eq!(number(fields_of(&body), "total_count"), 1);
    let (group_status, group_body) =
        call(&state, Some(&master), "/v2/model/info?access_group=group-a").await;
    assert_eq!(group_status, StatusCode::OK);
    assert_eq!(names(fields_of(&group_body)), vec!["first"]);
    let (wildcard_status, wildcard_body) =
        call(&state, Some(&master), "/v2/model/info?wildcard_only=true").await;
    assert_eq!(wildcard_status, StatusCode::OK);
    assert!(names(fields_of(&wildcard_body)).is_empty());
    assert_eq!(number(fields_of(&wildcard_body), "total_count"), 0);
    let (exclude_status, exclude_body) = call(
        &state,
        Some(&master),
        "/v2/model/info?exclude_auto_routers=true",
    )
    .await;
    assert_eq!(exclude_status, StatusCode::OK);
    assert_eq!(names(fields_of(&exclude_body)), vec!["first", "second"]);
}

#[tokio::test]
async fn v2_team_filter_requires_membership() {
    let state = state_of(CONFIG);
    let caller = key_caller();
    let (status, body) = call(&state, Some(&caller), "/v2/model/info?teamId=team-a").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let detail = object_field(fields_of(&body), "detail");
    assert_eq!(
        detail.get("error"),
        Some(&text("Not authorized to view this team's models"))
    );
}

#[tokio::test]
async fn v2_invalid_query_answers_422() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/v2/model/info?debug=maybe&page=0&size=abc",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let expected = Json::Object(object(vec![(
        "detail",
        Json::List(vec![
            Json::Object(object(vec![
                ("type", text("bool_parsing")),
                ("loc", Json::List(vec![text("query"), text("debug")])),
                (
                    "msg",
                    text("Input should be a valid boolean, unable to interpret input"),
                ),
            ])),
            Json::Object(object(vec![
                ("type", text("greater_than_equal")),
                ("loc", Json::List(vec![text("query"), text("page")])),
                ("msg", text("Input should be greater than or equal to 1")),
            ])),
            Json::Object(object(vec![
                ("type", text("int_parsing")),
                ("loc", Json::List(vec![text("query"), text("size")])),
                (
                    "msg",
                    text("Input should be a valid integer, unable to parse string as an integer"),
                ),
            ])),
        ]),
    )]));
    assert_eq!(body, expected);
}

#[tokio::test]
async fn v2_missing_caller_answers_401() {
    let state = state_of(CONFIG);
    let (status, body) = call(&state, None, "/v2/model/info").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let error = object_field(fields_of(&body), "error");
    assert_eq!(error.get("type"), Some(&text("auth_error")));
    assert_eq!(error.get("code"), Some(&text("401")));
}

#[tokio::test]
async fn v2_without_database_answers_500() {
    let state = state_of(NO_DB_CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let detail = object_field(fields_of(&body), "detail");
    assert_eq!(
        detail.get("error"),
        Some(&text(CommonProxyErrors::DbNotConnectedError.as_str()))
    );
}

#[tokio::test]
async fn v2_empty_router_answers_before_database() {
    let state = state_of("");
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/v2/model/info?page=3&size=7&sortBy=model_name&sortOrder=bogus",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = fields_of(&body);
    assert!(names(fields).is_empty());
    assert_eq!(number(fields, "total_count"), 0);
    assert_eq!(number(fields, "current_page"), 3);
    assert_eq!(number(fields, "total_pages"), 0);
    assert_eq!(number(fields, "size"), 7);
}

#[tokio::test]
async fn v2_debug_marks_the_client() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info?debug=true").await;
    assert_eq!(status, StatusCode::OK);
    let rows = data_rows(fields_of(&body));
    assert_eq!(rows.len(), 2);
    assert_eq!(
        fields_of(&rows[0]).get("openai_client"),
        Some(&text("None"))
    );
    assert_eq!(
        fields_of(&rows[1]).get("openai_client"),
        Some(&text("None"))
    );
}

#[tokio::test]
async fn v2_repeated_parameters_keep_the_last_value() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info?page=9&page=1&size=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(fields_of(&body), "current_page"), 1);
    assert_eq!(number(fields_of(&body), "size"), 1);
}

fn first_issue_type(body: &Json) -> String {
    let fields = fields_of(body);
    let items = match fields.get("detail") {
        Some(Json::List(items)) => items,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            panic!("detail list")
        }
    };
    match items
        .first()
        .map(fields_of)
        .and_then(|issue| issue.get("type"))
    {
        Some(Json::Text(kind)) => kind.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            panic!("issue type")
        }
    }
}

#[tokio::test]
async fn v2_parses_int_parameters_like_pydantic() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info?page=2.0&size=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(fields_of(&body), "current_page"), 2);
    assert_eq!(number(fields_of(&body), "size"), 1);
    let (fraction_status, fraction_body) =
        call(&state, Some(&master), "/v2/model/info?page=2.5").await;
    assert_eq!(fraction_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(first_issue_type(&fraction_body), "int_parsing");
    let (blank_status, blank_body) = call(&state, Some(&master), "/v2/model/info?page=").await;
    assert_eq!(blank_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(first_issue_type(&blank_body), "int_parsing");
    let (whole_status, whole_body) =
        call(&state, Some(&master), "/v2/model/info?page=123&size=10").await;
    assert_eq!(whole_status, StatusCode::OK);
    assert_eq!(number(fields_of(&whole_body), "current_page"), 123);
    assert_eq!(number(fields_of(&whole_body), "size"), 10);
    let (underscore_status, underscore_body) =
        call(&state, Some(&master), "/v2/model/info?page=1_0&size=2").await;
    assert_eq!(underscore_status, StatusCode::OK);
    assert_eq!(number(fields_of(&underscore_body), "current_page"), 10);
}

#[tokio::test]
async fn v2_parses_boolean_parameters_like_pydantic() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/v2/model/info?user_models_only=no&include_team_models=n&debug=off&exclude_auto_routers=f&wildcard_only=0",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(fields_of(&body)), vec!["first", "second"]);
    let (yes_status, yes_body) =
        call(&state, Some(&master), "/v2/model/info?wildcard_only=yes").await;
    assert_eq!(yes_status, StatusCode::OK);
    assert!(names(fields_of(&yes_body)).is_empty());
}

#[rstest]
#[case::user_models_only("/v2/model/info?user_models_only=true")]
#[case::include_team_models("/v2/model/info?include_team_models=true")]
#[tokio::test]
async fn v2_scope_filters_need_the_database(#[case] uri: &str) {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), uri).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let fields = fields_of(&body);
    assert!(matches!(fields.get("detail"), Some(Json::Text(_))));
}

#[tokio::test]
async fn v2_public_name_is_translated() {
    let state = state_of(
        "
general_settings:
  database_url: postgresql://user:password@127.0.0.1:1/betterlite
model_list:
  - model_name: model_name_team-a_internal
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: id-team-a, team_id: team-a, team_public_model_name: public-model}
",
    );
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/v2/model/info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(fields_of(&body)), vec!["public-model"]);
}

#[tokio::test]
async fn v2_agent_rows_append_after_the_sort() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call_with_agents(
        &state,
        Some(&master),
        "/v2/model/info?sortBy=model_name&sortOrder=asc",
        Some(agent_sources(false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = fields_of(&body);
    assert_eq!(names(fields), vec!["first", "second", "a2a/planner"]);
    assert_eq!(number(fields, "total_count"), 3);
}

#[tokio::test]
async fn v2_agent_rows_failure_keeps_the_models() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call_with_agents(
        &state,
        Some(&master),
        "/v2/model/info",
        Some(agent_sources(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = fields_of(&body);
    assert_eq!(names(fields), vec!["first", "second"]);
    assert_eq!(number(fields, "total_count"), 2);
}

// B845's discovery read through the route's router source: a stored record answers limits only while the catalog holds its index.
#[test]
fn router_source_reads_the_router_discovery_cache() {
    let state = state_of(CONFIG);
    let world = Arc::new(World::new(&state));
    let router = world.router.as_ref().expect("router");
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
    let view = RequestWorld {
        world: Arc::clone(&world),
        tasks: TaskTracker::new(),
        agents: None,
    };
    assert_eq!(
        view.discovered_model_info(Some("id-first"))
            .get("max_tokens"),
        Some(&Json::Number(Number::from(4321_u64)))
    );
    assert_eq!(
        view.discovered_model_info(Some("id-second")),
        JsonObject::new()
    );
    // LiteLLM writes str() of the async client here, an object repr docs/compatibility.md leaves out
    assert_eq!(view.async_client_name(Some("id-first")), None);
}

// The world hands its secret reads to the request's tracker so the server drains them at shutdown.
#[test]
fn decryption_shares_the_request_tracker() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    let tracker = TaskTracker::new();
    let decryption = world.decryption(&tracker);
    tracker.close();
    assert!(decryption.tasks.is_closed());
}

#[test]
fn world_reads_the_shared_secret_lookup() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    assert!(Arc::ptr_eq(&world.secrets, &state.shared.secrets));
}

const RESERVED_ROWS: &str = "
model_list:
  - model_name: complete
    litellm_params: {model: openai/gpt-4o}
    model_info:
      id: complete-id
      ptu_count: 2
      cost_per_ptu_per_hour: 3
      ptu_effective_from: '2026-01-01T00:00:00Z'
      team_id: os.environ/TEAM
  - model_name: unpaired
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: unpaired-id, ptu_count: 2, team_id: team-a}
  - model_name: undeclared
    litellm_params: {model: openai/gpt-4o-mini}
    model_info:
      ptu_count: 2
      cost_per_ptu_per_hour: 3
      ptu_effective_from: '2026-01-01T00:00:00Z'
      team_id: team-a
";

type Prepare = fn(&Config, &mut [ModelEntry]);

#[rstest]
#[case::management_attributed(prepare_management, "true", &["complete"][..], true)]
#[case::management_unattributed(
    prepare_management,
    "false",
    &["complete", "unpaired", "undeclared"][..],
    false
)]
#[case::model_info_attributed(lay_over, "true", &["complete"][..], true)]
#[case::model_info_unattributed(
    lay_over,
    "false",
    &["complete", "unpaired", "undeclared"][..],
    false
)]
fn route_routers_register_only_complete_attributed_reservations(
    #[case] prepare: Prepare,
    #[case] flag: &str,
    #[case] registered: &[&str],
    #[case] zeroed: bool,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("TEAM".to_owned(), "team-a".to_owned())]),
    }
    .load(RESERVED_ROWS)
    .expect("the reserved rows load");
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let environment = BTreeMap::from([(
        "LITELLM_ENABLE_PTU_COST_ATTRIBUTION".to_owned(),
        flag.to_owned(),
    )]);
    let shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    let router = build_router(&config, prepare, &shared).expect("the route router builds");
    let snapshot = router.catalog_snapshot();
    let names: Vec<&str> = snapshot
        .models
        .iter()
        .map(|deployment| deployment.model_name.as_str())
        .collect();
    assert_eq!(names, registered);
    assert_eq!(
        snapshot.models[0]
            .litellm_params
            .contains_key("input_cost_per_token"),
        zeroed
    );
    assert_eq!(
        snapshot.models[0].model_info.get("team_id"),
        Some(&text("team-a"))
    );
}

#[test]
fn failed_secret_reads_leave_the_model_router_unavailable() {
    let state = state_of(
        "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o}\n    model_info: {ptu_count: os.environ/oidc/env/COUNT}\n",
    );
    assert!(World::new(&state).router.is_none());
}

#[derive(Default)]
struct RouteManager(Mutex<Vec<String>>);

impl CustomSecretManager for RouteManager {
    fn secret_manager_name(&self) -> &'static str {
        "routes"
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
        assert!(Handle::try_current().is_err());
        self.0.lock().unwrap().push(secret_name.to_owned());
        Ok(match secret_name {
            "WRITER" => Some(SecretString::from("postgresql://localhost/db")),
            "TEAM" => Some(SecretString::from("managed")),
            PTU_COST_ATTRIBUTION_ENV_VAR => Some(SecretString::from("true")),
            _ => None,
        })
    }
}

#[tokio::test]
async fn model_info_and_tool_policy_read_the_installed_manager() {
    let mut config = ConfigLoader {
        lookup: BTreeMap::from([("TEAM".to_owned(), "local".to_owned())]),
    }
    .load(RESERVED_ROWS)
    .unwrap();
    config.sections.database_urls.config_url = Some(SecretString::from("os.environ/WRITER"));
    let state = state_for(&config);
    let recorder = Arc::new(RouteManager::default());
    let manager = Arc::clone(&recorder);
    *state.shared.secrets.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(manager),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    }));
    let rows = World::new(&state).rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        object_field(&rows[0], "model_info").get("team_id"),
        Some(&text("managed"))
    );
    let catalog =
        ConfigCatalog::from_config(&config, &state.shared.secrets, &state.shared.environment);
    let deployments = catalog.deployments().unwrap();
    assert_eq!(deployments.len(), 1);
    assert_eq!(
        deployments[0].model_info.get("team_id"),
        Some(&text("managed"))
    );
    let _routes = tool_policy::routes(&state);
    assert!(recorder.0.lock().unwrap().iter().any(|key| key == "WRITER"));
}
