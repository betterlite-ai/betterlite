mod error;
mod reply;
mod tests;

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_admission::input::CommonChecksRun;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::auto_router_preview::error::RoutingTestError;
use betterlite_server_inference::auto_router_preview::{RoutingAnswer, RoutingTest};
use betterlite_server_inference::router_preview_validation::calls::{
    authorize_calls, billable_models,
};
use betterlite_server_inference::router_preview_validation::error::PreviewError;
use betterlite_server_inference::router_preview_validation::{Access, MAX_BYTES, authorize, parse};
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_write_fields::teams::{TeamRows, WriterTeamRows};
use chrono::Utc;
use futures_util::FutureExt as _;

use self::error::TestRoutingError;
use self::reply::answer;
use super::router_preview_validation::member_actor;
use super::with_request_timeout;
use crate::app::inference::pre_call::router_view::RouterRows;
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_budgets::{KeyBudgetRule, budget_admission};
use crate::error_body::unauthenticated;
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;
use crate::state::shared::routed_stores;

const TEST_ROUTING: &str = "/auto_router/test_routing";

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let router = Router::new()
        .route(TEST_ROUTING, post(handle))
        .with_state(Arc::clone(state));
    with_request_timeout(router)
}

// the admission the auth service installed for this request, whose central checks the dry run re-runs for its scoped actor
struct Rules {
    admission: Option<Arc<AuthAdmissionRule>>,
    headers: HeaderMap,
}

// one routing test's caller: the authenticated key, its dry-run access and the request's rules
struct Caller<'caller> {
    state: &'caller Arc<ServerState>,
    key: &'caller UserAPIKeyAuth,
    access: Access,
    rules: Rules,
}

// the caller's model access view and the entity lookups behind can_key_call_resolved_model
struct Grants<'grants> {
    models: &'grants ModelAccessContext<'grants>,
    deps: &'grants ResolvedDeps<'grants>,
}

// the turn under test: the resolved body, its messages and the request kwargs the checks and the hook enrich
struct Turn {
    test: RoutingTest,
    messages: Vec<JsonObject>,
    kwargs: JsonObject,
}

async fn handle(
    State(state): State<Arc<ServerState>>,
    auth: Option<Extension<AuthContext>>,
    admission: Option<Extension<Arc<AuthAdmissionRule>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(key) = auth.and_then(|Extension(context)| context.principal.source_key.0) else {
        return unauthenticated();
    };
    let rules = Rules {
        admission: admission.map(|Extension(rule)| rule),
        headers,
    };
    match run(&state, &key, rules, body).boxed().await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error.response(),
    }
}

// preview_auto_router_routing: parse the body and authorize the dry run before anything else reads it
async fn run(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    rules: Rules,
    body: Body,
) -> Result<RoutingAnswer, TestRoutingError> {
    let bytes = to_bytes(body, MAX_BYTES)
        .await
        .map_err(|_source| PreviewError::TooLarge)?;
    let test: RoutingTest = parse(&bytes)?;
    let messages = test.messages().map_err(PreviewError::Body)?;
    let team_caller = TeamCaller::try_from(key).map_err(|_source| PreviewError::NoAccess)?;
    let teams = state
        .shared
        .db
        .clone()
        .map(|writer| WriterTeamRows { writer });
    let rows = teams.as_ref().map(|source| -> &dyn TeamRows { source });
    let access = authorize(&team_caller, test.team_id.as_deref(), rows).await?;
    let router = state
        .shared
        .router
        .get()
        .ok_or(RoutingTestError::NoRouter)?;
    let caller = Caller {
        state,
        key,
        access,
        rules,
    };
    let turn = Turn {
        kwargs: test.request_kwargs(&messages),
        test,
        messages,
    };
    Box::pin(granted(&caller, &router, turn)).await
}

// the saved router, the member's scoped actor and the caller's own checks, over one model access view
async fn granted(
    caller: &Caller<'_>,
    router: &Arc<ProxyRouter>,
    mut turn: Turn,
) -> Result<RoutingAnswer, TestRoutingError> {
    let catalog = RouterRows {
        router: Some(Arc::clone(router)),
    };
    let tasks = &caller.state.auth_key_lookup.tasks;
    let rule = production_rule(caller.state, caller.key, tasks, Some(&catalog))
        .map_err(TestRoutingError::Rule)?;
    let depth = caller.state.auth_model_patterns.max_recurse_depth;
    let models = rule.access_context(depth);
    let admission = rule.member_checks.admission(&models);
    let deps = ResolvedDeps {
        teams: rule.teams.as_deref(),
        projects: rule.projects.as_deref(),
        admission: Some(&admission),
        now: (rule.now)(),
    };
    let grants = Grants {
        models: &models,
        deps: &deps,
    };
    Box::pin(saved(caller, router, &mut turn.test, &grants)).await?;
    let mut actor = Box::pin(scoped(caller, &turn.test)).await?;
    Box::pin(admitted(caller, &mut actor, &mut turn, &grants)).await?;
    Box::pin(answer(caller, &actor, turn)).await
}

// _authorize_member_dry_run_config's team-scoped actor for a member, the caller's own key otherwise
async fn scoped(
    caller: &Caller<'_>,
    test: &RoutingTest,
) -> Result<UserAPIKeyAuth, TestRoutingError> {
    let Access::Member(team) = &caller.access else {
        return Ok(caller.key.clone());
    };
    let config = &test.complexity_router_config;
    let default_model = test.default_model.as_deref();
    let actor = member_actor(caller.state, caller.key, team, config, default_model);
    Ok(Box::pin(actor).await?)
}

// _resolve_saved_routing_test: the saved deployment's config replaces the body's once the caller may call it
async fn saved(
    caller: &Caller<'_>,
    router: &ProxyRouter,
    test: &mut RoutingTest,
    grants: &Grants<'_>,
) -> Result<(), TestRoutingError> {
    let Some(id) = test.saved_model_id.clone() else {
        return Ok(());
    };
    let snapshot = router.catalog_snapshot();
    // the lookup holds the router's provider inference, which is not Sync, so the row leaves it before the await
    let found = router
        .catalog_queries(&snapshot)
        .lookup
        .get_deployment(&id)?
        .cloned();
    let name = test.saved_name(found.as_ref(), matches!(caller.access, Access::Proxy))?;
    let model = RequestedModels::One(name.to_owned());
    can_key_call_resolved_model(&model, caller.key, grants.models, grants.deps)
        .await
        .map_err(|denial| PreviewError::Member(MemberRouterError::Denied(denial)))?;
    if let Some(deployment) = &found {
        test.adopt(deployment)?;
    }
    Ok(())
}

// a member's test that calls a model runs the serving admission, then every test's billable models meet the key
async fn admitted(
    caller: &Caller<'_>,
    actor: &mut UserAPIKeyAuth,
    turn: &mut Turn,
    grants: &Grants<'_>,
) -> Result<(), TestRoutingError> {
    let config = &turn.test.complexity_router_config;
    if matches!(caller.access, Access::Member(_)) && !billable_models(config).is_empty() {
        // _run_centralized_common_checks through the gate the auth service installed; without one the member cannot be checked
        let admission = caller
            .rules
            .admission
            .as_deref()
            .ok_or(PreviewError::NoAccess)?;
        let run = CommonChecksRun {
            token: &mut *actor,
            route: TEST_ROUTING,
            method: Some("POST"),
            headers: &caller.rules.headers,
            query: &JsonObject::new(),
            body: &mut turn.kwargs,
            force_virtual_key_checks: admission.force_virtual_key_checks,
        };
        admission.checks.run(run).await?;
    }
    let limits = key_budget(caller.state)?;
    let settings = &caller.state.auth_key_budgets.settings;
    let budget = budget_admission(&limits, settings, Utc::now());
    authorize_calls(config, actor, grants.models, grants.deps, &budget).await?;
    Ok(())
}

// _virtual_key_max_budget_check over the spend counters, alerts and window parser the serving checks read
fn key_budget(state: &Arc<ServerState>) -> Result<KeyBudgetRule, PreviewError> {
    let tasks = &state.auth_key_lookup.tasks;
    let central = state
        .virtual_key_auth
        .central_ports
        .install(state, || routed_stores(state), tasks)
        .ok_or(PreviewError::NoAccess)?;
    let shared = &central.collaborators;
    Ok(KeyBudgetRule {
        auth: None,
        user_email: None,
        reader: Some(Arc::clone(&shared.spend)),
        alerts: shared.teams.member_alerts.clone(),
        durations: shared.teams.durations.clone(),
        throttle_pct: state.auth_key_validation.throttle_pct,
        clock: Utc::now,
        applied: Mutex::new(None),
    })
}
