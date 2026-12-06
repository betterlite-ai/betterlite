use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::routing::post;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::team_member_resets::error::ResetError;
use betterlite_server_management::team_member_resets::postgres::PostgresMemberResets;
use betterlite_server_management::team_member_resets::request::reset_spend_target;
use betterlite_server_management::team_member_resets::service::{
    BudgetResetResponse, MemberResets, SpendResetResponse,
};
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

mod adapter;
mod error;

use self::adapter::{BudgetDefaults, GatewaySpendReset, LookupAccess, MISSING_TEAMS};
use self::error::{ResetRouteError, facts};

const SPEND_PATH: &str = "/team/{team_id}/member/{user_id}/reset_spend";
const BUDGET_PATH: &str = "/team/{team_id}/member/{user_id}/reset_budget";

// The collaborators both member-reset routes read; B052 and B865 are installed on each handler.
struct ResetState {
    server: Arc<ServerState>,
    database: Option<Arc<PostgresMemberResets>>,
    access: LookupAccess,
    invalidation: Arc<GatewaySpendReset>,
    defaults: BudgetDefaults,
}

impl ResetState {
    // Without a database the team read never runs: B003 raises LiteLLM's own "DB not connected" first.
    #[cfg_attr(test, mutants::skip)]
    fn service(&self) -> MemberResets<'_> {
        match self.database.as_deref() {
            Some(resets) => MemberResets {
                database: Some(resets),
                teams: resets,
                access: &self.access,
                defaults: &self.defaults,
                invalidation: self.invalidation.as_ref(),
            },
            None => MemberResets {
                database: None,
                teams: &MISSING_TEAMS,
                access: &self.access,
                defaults: &self.defaults,
                invalidation: self.invalidation.as_ref(),
            },
        }
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let tasks = TaskTracker::new();
    let database = cli_writer_store(state).map(|store| {
        Arc::new(PostgresMemberResets::new(
            store,
            state.config.sections.database_failures.deadline_seconds,
            tasks.clone(),
        ))
    });
    let access = LookupAccess {
        access: state
            .auth_key_validation
            .user_lookup(state, Some(&tasks))
            .map(TeamAccess::from),
    };
    let reset_state = Arc::new(ResetState {
        server: Arc::clone(state),
        database,
        access,
        invalidation: Arc::new(GatewaySpendReset::new(&state.config)),
        defaults: BudgetDefaults,
    });
    Router::new()
        .route(SPEND_PATH, post(reset_spend))
        .route(BUDGET_PATH, post(reset_budget))
        .with_state(reset_state)
}

#[cfg_attr(test, mutants::skip)]
async fn reset_spend(
    State(state): State<Arc<ResetState>>,
    Path((team_id, user_id)): Path<(String, String)>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<SpendResetResponse>, ResetRouteError> {
    Box::pin(handle_spend(&state, caller, &team_id, &user_id, &body)).await
}

// FastAPI validates ResetSpendRequest before the handler, so the body decodes before every check.
#[cfg_attr(test, mutants::skip)]
async fn handle_spend(
    state: &ResetState,
    caller: Option<Extension<AuthContext>>,
    team_id: &str,
    user_id: &str,
    body: &Bytes,
) -> Result<Json<SpendResetResponse>, ResetRouteError> {
    let value = serde_json::from_slice::<JsonValue>(body).map_err(|error| {
        ResetError::RequestValidation {
            message: error.to_string(),
        }
    })?;
    let target = reset_spend_target(&value)?;
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth =
        default_management_auth(source_key.as_ref()).map_err(ResetRouteError::DefaultAuth)?;
    let team_caller = TeamCaller::try_from(&auth).map_err(ResetError::from)?;
    let service = state.service();
    let call = ManagementCall {
        function_name: "reset_team_member_spend_fn",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let effects = NoEffects;
    let limits = ApiLimits::default();
    let deps = no_effect_deps(
        &state.server.config.sections.request_body,
        &limits,
        &effects,
        &auth,
    );
    let response = management_endpoint_wrapper::<
        SpendResetResponse,
        ResetError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, async move {
        service
            .reset_spend(&team_caller, team_id, user_id, target)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    })
    .await?;
    Ok(Json(response))
}

#[cfg_attr(test, mutants::skip)]
async fn reset_budget(
    State(state): State<Arc<ResetState>>,
    Path((team_id, user_id)): Path<(String, String)>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<BudgetResetResponse>, ResetRouteError> {
    Box::pin(handle_budget(&state, caller, &team_id, &user_id)).await
}

// The budget reset has no body and no self-reset check; every other check matches the spend reset.
#[cfg_attr(test, mutants::skip)]
async fn handle_budget(
    state: &ResetState,
    caller: Option<Extension<AuthContext>>,
    team_id: &str,
    user_id: &str,
) -> Result<Json<BudgetResetResponse>, ResetRouteError> {
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth =
        default_management_auth(source_key.as_ref()).map_err(ResetRouteError::DefaultAuth)?;
    let team_caller = TeamCaller::try_from(&auth).map_err(ResetError::from)?;
    let service = state.service();
    let call = ManagementCall {
        function_name: "reset_team_member_budget_fn",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let effects = NoEffects;
    let limits = ApiLimits::default();
    let deps = no_effect_deps(
        &state.server.config.sections.request_body,
        &limits,
        &effects,
        &auth,
    );
    let response = management_endpoint_wrapper::<
        BudgetResetResponse,
        ResetError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, async move {
        service
            .reset_budget(&team_caller, team_id, user_id)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    })
    .await?;
    Ok(Json(response))
}
