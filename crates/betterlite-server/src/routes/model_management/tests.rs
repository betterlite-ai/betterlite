#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_mcp::agent_endpoints::agent_models::AgentModelRows;
use betterlite_server_mcp::agent_endpoints::agent_reads::access::{
    AgentAccessPolicy, AgentRegistryAccess,
};
use tower::ServiceExt as _;

use super::routes;
use super::state::team_public_names;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::{snapshot_over, state_for};
use crate::state::ServerState;

const CONFIG: &str = "
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini}
";

fn state_of() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .expect("config");
    state_for(&config)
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

fn text(row: &Json, field: &str) -> String {
    let Json::Object(fields) = row else {
        panic!("row object");
    };
    let Some(Json::Text(name)) = fields.get(field) else {
        panic!("{field} text");
    };
    name.clone()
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
fn public_names(body: &Json) -> Vec<String> {
    let mut public = Vec::new();
    for row in rows(body, "data") {
        let Json::Object(fields) = row else {
            panic!("row object");
        };
        if fields.get("is_public_model_group") == Some(&Json::Bool(true)) {
            public.push(text(row, "model_group"));
        }
    }
    public
}

async fn call_with_agents(
    app: &Router,
    caller: Option<&AuthContext>,
    uri: &str,
    agents: Option<AgentModelRows>,
) -> (StatusCode, Json) {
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
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json body"))
}

#[tokio::test]
async fn agent_rows_append_after_the_model_group_filter() {
    let state = state_of();
    let app = routes(&state);
    let master = master_caller();
    let (status, body) = call_with_agents(
        &app,
        Some(&master),
        "/model_group/info?model_group=first",
        Some(agent_sources(false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body), vec!["first", "a2a/planner"]);
    let (missing_status, missing_body) = call_with_agents(
        &app,
        Some(&master),
        "/model_group/info?model_group=missing",
        Some(agent_sources(false)),
    )
    .await;
    assert_eq!(missing_status, StatusCode::OK);
    assert_eq!(names(&missing_body), vec!["a2a/planner"]);
    let (failed_status, failed_body) = call_with_agents(
        &app,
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
    let state = state_of();
    let app = routes(&state);
    let master = master_caller();
    let (_status, configured) =
        call_with_agents(&app, Some(&master), "/model_group/info", None).await;
    assert!(public_names(&configured).is_empty());
    state.shared.config_sync.runtime_overrides.set(
        "public_model_groups",
        JsonValue::Array(vec![JsonValue::String("second".to_owned())]),
    );
    let (status, stored) = call_with_agents(&app, Some(&master), "/model_group/info", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        public_names(&stored),
        vec!["second"],
        "the next request reads the stored list over the config one"
    );
}

fn deprecated_names(body: &Json) -> Vec<String> {
    rows(body, "upcoming")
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
    let state = state_for(&config);
    let app = routes(&state);
    let master = master_caller();
    let (_status, before) =
        call_with_agents(&app, Some(&master), "/model/deprecations", None).await;
    assert!(deprecated_names(&before).is_empty());
    state.shared.model_cost.store(snapshot_over(
        r#"{"retiring-model": {"litellm_provider": "openai", "deprecation_date": "2999-01-01"}}"#,
    ));
    let (status, after) = call_with_agents(&app, Some(&master), "/model/deprecations", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deprecated_names(&after), vec!["retiring"]);
}

// TeamModelNameTranslator's map, shared with /v1/models: a team row's public name only while use_team_public_model_name holds
#[test]
fn team_public_names_follow_use_team_public_model_name() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: model_name_t1_abc\n    litellm_params: {model: openai/gpt-4o}\n")
    .expect("config");
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let model_info = &mut parts.entries[0].model_info;
    model_info.insert("team_id".to_owned(), Json::Text("t1".to_owned()));
    model_info.insert(
        "team_public_model_name".to_owned(),
        Json::Text("gpt-team".to_owned()),
    );
    let router = ProxyRouter::build(parts).expect("router");
    assert!(team_public_names(Some(&router), false).is_empty());
    assert!(team_public_names(None, true).is_empty());
    assert_eq!(
        team_public_names(Some(&router), true),
        BTreeMap::from([("model_name_t1_abc".to_owned(), "gpt-team".to_owned())])
    );
}
