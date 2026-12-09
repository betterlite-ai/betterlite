pub mod error;
pub mod joins;
pub mod query;
pub mod state;
mod tests;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

use self::error::{ListingRefusal, internal_failure};
use self::query::AgentListQuery;
use self::state::AgentReadState;
use crate::agent_credentials::response::redact_sensitive_agent_fields;
use crate::agent_endpoints::agent_lookup::get_agent_by_id;
use crate::agent_endpoints::agent_reads::convert::core_agent;
use crate::agent_endpoints::agent_reads::{AgentKeyRow, AgentSpendRow};
use crate::agent_endpoints::health::filter_healthy_agents;
use crate::agent_endpoints::search::AgentSearchRuntime;
use crate::agent_endpoints::search::rank::rank_agents_by_query;

const LIST_PATH: &str = "/v1/agents";
const AGENT_PATH: &str = "/v1/agents/{agent_id}";

// LiteLLM's two [beta] A2A Agents read routes: GET /v1/agents and GET /v1/agents/{agent_id}.
pub fn agent_read_routes(state: AgentReadState) -> Router {
    Router::new()
        .route(LIST_PATH, get(list_agents))
        .route(AGENT_PATH, get(get_agent_by_id))
        .with_state(state)
}

async fn list_agents(
    State(state): State<AgentReadState>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let auth = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(error) => return internal_failure(&error.to_string()),
    };
    // FastAPI solves the authentication dependency before it validates the query parameters.
    let params = match query::parse_list_query(raw_query.as_deref()) {
        Ok(params) => params,
        Err(issues) => return query::validation_response(issues),
    };
    match list_body(&state, &auth, &context, &params).await {
        Ok(agents) => Json(agents).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

// The body of LiteLLM's get_agents in its order: feature check, accessible agents, spend and keys, is_public, health, ranking, redaction.
async fn list_body(
    state: &AgentReadState,
    auth: &UserAPIKeyAuth,
    context: &AuthContext,
    params: &AgentListQuery,
) -> Result<Vec<AgentJson>, ListingRefusal> {
    state.features.check(&context.principal).await?;
    let accessible = state.access.accessible(auth).await?;
    let mut agents = convert_agents(&accessible)?;
    if state.reads.has_database() && !agents.is_empty() {
        joins::join::<AgentSpendRow>(&mut agents, state.registry.as_ref(), state.reads.as_ref())
            .await?;
        joins::join::<AgentKeyRow>(&mut agents, state.registry.as_ref(), state.reads.as_ref())
            .await?;
    }
    let public_groups = state.settings.public_agent_groups();
    joins::mark_public(
        &mut agents,
        public_groups.as_deref(),
        state.registry.as_ref(),
    );
    let search_settings = state.settings.search_settings();
    if params.health_check {
        agents = filter_healthy_agents(agents, state.health.as_ref(), &search_settings).await;
    }
    if let Some(query) = params.query.as_deref() {
        let runtime = AgentSearchRuntime {
            embedders: state.embedders.as_ref(),
            index: state.index.as_ref(),
            caller: context,
        };
        agents = rank_agents_by_query(
            query,
            &agents,
            params.top_k,
            search_settings.embedding_model.as_deref(),
            runtime,
        )
        .await?;
    }
    redact_listing(state, context, &agents)
}

// The caller's admin standing and JWT settings over the listed agents, as B4774's redaction reads them.
fn redact_listing(
    state: &AgentReadState,
    context: &AuthContext,
    agents: &[AgentResponse],
) -> Result<Vec<AgentJson>, ListingRefusal> {
    let identity = caller_identity(&context.principal).map_err(ListingRefusal::Identity)?;
    let is_admin = identity.user_role.as_deref() == Some(PROXY_ADMIN_ROLE);
    let jwt = state.settings.jwt_agent_settings();
    Ok(redact_sensitive_agent_fields(
        agents,
        is_admin,
        jwt,
        state.masker.as_ref(),
    )?)
}

// B4776's registry stores the policy record; the typed core record is what health, ranking and redaction read.
fn convert_agents(agents: &[PolicyAgent]) -> Result<Vec<AgentResponse>, ListingRefusal> {
    let converted = agents
        .iter()
        .map(core_agent)
        .collect::<Result<Vec<AgentResponse>, _>>()
        .map_err(ListingRefusal::Convert)?;
    Ok(converted)
}
