use std::sync::Arc;

use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_auth::auth_resource_grants::search::GrantResult;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::CallType;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    HttpException, ProxyHookError,
};

// LiteLLM's `except Exception as e: detail=str(e)` for the list route, and the read behind every tool lookup
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct SearchToolSourceError {
    pub message: String,
}

// the router's current search tools, as B3273 stores them; no router and no tools are both an empty list
pub trait SearchToolSource: Send + Sync {
    fn entries(&self) -> Result<Arc<[SearchToolEntry]>, SearchToolSourceError>;
}

// B749's can_key_call_search_tool and can_team_call_search_tool, behind a trait so the route tests pick the answer
pub trait SearchToolChecks: Send + Sync {
    fn can_key_call_search_tool(&self, name: &str, key: &UserAPIKeyAuth) -> GrantResult;
    fn can_team_call_search_tool(&self, name: &str, team: Option<&LiteLLMTeamTable>)
    -> GrantResult;
}

// B737's get_team_object, answered from the auth cache and the database
#[async_trait]
pub trait SearchTeamLookup: Send + Sync {
    async fn team_object(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError>;
}

// B1103's preparation reads the caller's key, the body and the request parts
pub struct PrepareCall<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call mut JsonObject,
    pub request: &'call Parts,
}

// B8393's pre-call hook reads the caller's key and the body, and edits the body
pub struct PreCallCall<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call mut JsonObject,
    pub route_type: CallType,
}

// the dispatch handle reads the caller's key and the finished body
pub struct DispatchCall<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call JsonObject,
    pub route_type: CallType,
}

// base_process_llm_request's steps: B1103's preparation, B8393's pre-call hook, the asearch dispatch and B8395's failure hook
#[async_trait]
pub trait SearchPipeline: Send + Sync {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<(), ProxyHookError>;

    async fn pre_call(&self, call: PreCallCall<'_>) -> Result<(), ProxyHookError>;

    async fn dispatch(&self, call: DispatchCall<'_>) -> Result<Json, ProxyHookError>;

    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonObject,
        error: &ProxyHookError,
    ) -> Option<HttpException>;
}

// the ports every search handler reads, injected so the handlers run without a server
#[derive(Clone)]
pub struct SearchCallState {
    pub source: Arc<dyn SearchToolSource>,
    pub checks: Arc<dyn SearchToolChecks>,
    pub teams: Arc<dyn SearchTeamLookup>,
    pub pipeline: Arc<dyn SearchPipeline>,
}

impl SearchCallState {
    #[must_use]
    pub fn new(
        source: Arc<dyn SearchToolSource>,
        checks: Arc<dyn SearchToolChecks>,
        teams: Arc<dyn SearchTeamLookup>,
        pipeline: Arc<dyn SearchPipeline>,
    ) -> Self {
        Self {
            source,
            checks,
            teams,
            pipeline,
        }
    }
}
