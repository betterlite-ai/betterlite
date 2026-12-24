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
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::agent_endpoints::agent_models::AgentModelRows;
use betterlite_server_mcp::agent_endpoints::agent_reads::access::{
    AgentAccessPolicy, AgentRegistryAccess,
};
use tower::ServiceExt as _;

use super::routes;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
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

fn row_name(row: &Json) -> String {
    let Json::Object(fields) = row else {
        panic!("row object");
    };
    let Some(Json::Text(name)) = fields.get("model_group") else {
        panic!("model_group text");
    };
    name.clone()
}

fn rows(body: &Json) -> &[Json] {
    let Json::Object(fields) = body else {
        panic!("body object");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    rows
}

fn names(body: &Json) -> Vec<String> {
    rows(body).iter().map(row_name).collect()
}

// the groups _get_model_group_info marks is_public_model_group
fn public_names(body: &Json) -> Vec<String> {
    let mut public = Vec::new();
    for row in rows(body) {
        let Json::Object(fields) = row else {
            panic!("row object");
        };
        if fields.get("is_public_model_group") == Some(&Json::Bool(true)) {
            public.push(row_name(row));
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
    let Json::Object(fields) = body else {
        panic!("body object");
    };
    let Some(Json::List(upcoming)) = fields.get("upcoming") else {
        panic!("upcoming list");
    };
    upcoming
        .iter()
        .map(|row| {
            let Json::Object(info) = row else {
                panic!("row object");
            };
            let Some(Json::Text(name)) = info.get("model_name") else {
                panic!("model_name text");
            };
            name.clone()
        })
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
