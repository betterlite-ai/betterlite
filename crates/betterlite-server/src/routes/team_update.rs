use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_model_patterns::view::DeploymentView;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use betterlite_server_management::organization_members::service::MemberCaller;
use betterlite_server_management::team_request_contracts::update::UpdateTeamRequest;
use betterlite_server_management::team_update::error::TeamUpdateError;
use betterlite_server_management::team_update::execute::{
    TeamUpdateCaller, TeamUpdateResponse, TeamUpdateSettings, update_team,
};
use betterlite_server_spend::budget_api::caller::Caller as BudgetCaller;
use chrono::Utc;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::routing::router_weights;
use crate::state::ServerState;

use self::effects::UpdateEffects;
use self::state::{TeamUpdateRouteState, member_defaults, router_view};

mod effects;
mod error;
mod request;
mod state;

const UPDATE_PATH: &str = "/team/update";

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(UPDATE_PATH, post(update_team_handler))
        .with_state(Arc::new(TeamUpdateRouteState::build(state)))
}

// The caller facts one request resolves before update_team runs; the key is kept for the wrapper.
struct Presented {
    context: AuthContext,
    auth: UserAPIKeyAuth,
    budget_caller: BudgetCaller,
    member_caller: MemberCaller,
    changed_by: Option<String>,
}

#[cfg_attr(test, mutants::skip)]
impl Presented {
    fn new(context: AuthContext, headers: &HeaderMap) -> Result<Self, Box<Response>> {
        let presented = context.principal.source_key.0.clone();
        let auth = default_management_auth(presented.as_ref()).map_err(|error| {
            tracing::error!(error = %error, "the team update caller cannot be read");
            Box::new((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response())
        })?;
        let budget_caller = BudgetCaller::from_principal(&context.principal).map_err(|error| {
            tracing::error!(error = %error, "the team update budget caller cannot be read");
            Box::new((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response())
        })?;
        let identity = caller_identity(&context.principal).map_err(|error| {
            tracing::error!(error = %error, "the team update member caller cannot be read");
            Box::new((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response())
        })?;
        let member_caller = MemberCaller {
            user_id: identity.user_id,
            user_role: identity.user_role,
            admin_view: caller_has_admin_view(&context.principal),
        };
        let changed_by = headers
            .get("litellm-changed-by")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Ok(Self {
            context,
            auth,
            budget_caller,
            member_caller,
            changed_by,
        })
    }
}

// update_team: the body decodes first, then B052's AuthContext names the caller and B865 wraps the call.
#[cfg_attr(test, mutants::skip)]
async fn update_team_handler(
    State(state): State<Arc<TeamUpdateRouteState>>,
    authenticated: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = authenticated else {
        return unauthenticated();
    };
    if let Err(error) = router_weights::parse_request_settings(body.as_ref()) {
        return error::failure(&TeamUpdateError::http(400, &error.to_string()));
    }
    let request = match request::decode(body.as_ref()) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    match Presented::new(context, &headers) {
        Ok(presented) => respond(&state, request, &presented).await,
        Err(response) => *response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn respond(
    state: &TeamUpdateRouteState,
    request: UpdateTeamRequest,
    presented: &Presented,
) -> Response {
    let caller = TeamUpdateCaller {
        auth: &presented.auth,
        principal: &presented.context.principal,
        litellm_changed_by: presented.changed_by.as_deref(),
    };
    let settings = settings_of(state);
    let view = router_view(&state.server);
    let model_cost = state.model_cost.load();
    let effects = effects_of(state, presented, &view, &model_cost.catalog);
    let call = ManagementCall {
        function_name: "update_team",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: presented.context.principal.source_key.0.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let no_effects = NoEffects;
    let limits = ApiLimits::default();
    let deps = no_effect_deps(
        &state.server.config.sections.request_body,
        &limits,
        &no_effects,
        &presented.auth,
    );
    let future = async move {
        update_team(request, &caller, &settings, &effects)
            .await
            .map_err(|error| ManagementFailure {
                exception: error::facts(&error),
                error,
            })
    };
    dispatch(call, deps, future).await
}

#[cfg_attr(test, mutants::skip)]
async fn dispatch<Handler>(
    call: ManagementCall<'_>,
    deps: ManagementDeps<'_, NoEffects, NoEffects, NoEffects>,
    handler: Handler,
) -> Response
where
    Handler: Future<Output = Result<TeamUpdateResponse, ManagementFailure<TeamUpdateError>>> + Send,
{
    match Box::pin(management_endpoint_wrapper::<
        TeamUpdateResponse,
        TeamUpdateError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, handler))
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(error) => error::failure(&error),
    }
}

#[cfg_attr(test, mutants::skip)]
fn settings_of(state: &TeamUpdateRouteState) -> TeamUpdateSettings<'_> {
    TeamUpdateSettings {
        general: &state.general,
        team_fields: &state.server.config.sections.team_fields,
        budget_reset: &state.server.config.sections.budget_reset,
        database_tz: &state.zones,
        now: Utc::now(),
    }
}

#[cfg_attr(test, mutants::skip)]
fn effects_of<'state>(
    state: &'state TeamUpdateRouteState,
    presented: &'state Presented,
    view: &'state DeploymentView,
    catalog: &'state ModelCatalog,
) -> UpdateEffects<'state> {
    UpdateEffects {
        stores: state.stores.as_ref(),
        server: &state.server,
        access: state.access.as_ref(),
        view,
        global_model_aliases: &state.global_model_aliases,
        catalog,
        router_configured: state.router_configured,
        member_defaults: member_defaults(&state.server),
        member_caller: &presented.member_caller,
        invalidation: state.invalidation.as_deref(),
        inflight: &state.inflight,
        audit: state.audit.as_ref(),
        audit_spawner: &state.audit_spawner,
        cipher: &state.cipher,
        budget: state.budget.as_deref(),
        budget_caller: &presented.budget_caller,
        reset: &state.server.config.sections.budget_reset,
        zones: &state.zones,
        user_id: presented
            .context
            .principal
            .user
            .as_ref()
            .map(|user| user.id.as_str()),
    }
}

mod tests;
