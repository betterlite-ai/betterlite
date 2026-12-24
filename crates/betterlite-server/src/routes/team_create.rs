mod budget;
pub(crate) mod engine;
mod request;
mod respond;
mod tests;
mod wiring;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{Method, StatusCode, header, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::team_limits::Settings as TeamLimitSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_management::team_create::error::TeamCreateError;
use betterlite_server_management::team_create::postgres::PostgresTeamCreate;
use betterlite_server_management::team_create::service::{
    TeamCreateCall, TeamCreatePorts, TeamCreateSettings, create_team,
};
use betterlite_server_management::team_logging_controls::caller::LoggingCaller;
use betterlite_server_management::team_member_budgets::ports::UuidHex;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use chrono::{DateTime, Utc};

use self::budget::{TeamBudgetSelection, TeamBudgetWrites};
use self::engine::Engine;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::routing::router_weights;
use crate::state::ServerState;

// a caller router may already serve POST /team/new, so the method is checked here instead of in an explicit method route
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/team/new", any(new_team))
        .with_state(Arc::new(engine::build(state)))
}

fn caller_identity(
    context: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
) -> Option<(Principal, Option<UserAPIKeyAuth>)> {
    if let Some(Extension(auth)) = context {
        let presented = auth.principal.source_key.0.clone();
        return Some((auth.principal, presented));
    }
    let Extension(resolved) = token?;
    let projection = Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: None,
        scopes: &[],
        credential_ref: None,
        network: None,
    };
    Some((principal_from_key(&resolved, projection), Some(resolved)))
}

async fn new_team(
    State(engine): State<Arc<Engine>>,
    parts: Parts,
    caller: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Response {
    if parts.method != Method::POST {
        return ([(header::ALLOW, "POST")], StatusCode::METHOD_NOT_ALLOWED).into_response();
    }
    let Some((principal, presented)) = caller_identity(caller, token) else {
        return unauthenticated();
    };
    if let Err(error) = router_weights::parse_request_settings(body.as_ref()) {
        let failure = TeamCreateError::Http {
            status: 400,
            message: error.to_string(),
        };
        return respond::render(&engine.notices, &failure);
    }
    let request = match request::decode(body.as_ref()) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let auth = match default_management_auth(presented.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            tracing::error!(error = %error, "the team create caller cannot be read");
            return respond::internal_error();
        }
    };
    let changed_by = parts
        .headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok());
    match call_service(&engine, &request, &auth, &principal, changed_by).await {
        Ok(team) => Json(team).into_response(),
        Err(error) => respond::render(&engine.notices, &error),
    }
}

struct Run<'run> {
    engine: &'run Engine,
    request: &'run NewTeamRequest,
    caller: &'run UserAPIKeyAuth,
    principal: &'run Principal,
    litellm_changed_by: Option<&'run str>,
}

pub(crate) async fn call_service(
    engine: &Arc<Engine>,
    request: &NewTeamRequest,
    caller: &UserAPIKeyAuth,
    principal: &Principal,
    litellm_changed_by: Option<&str>,
) -> Result<LiteLLMTeamTable, TeamCreateError> {
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, caller);
    let call = ManagementCall {
        function_name: "new_team",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(caller),
        parent_otel_span: None,
        http_request: None,
    };
    let run = Run {
        engine,
        request,
        caller,
        principal,
        litellm_changed_by,
    };
    let future = async move {
        create(&run).await.map_err(|error| ManagementFailure {
            exception: respond::facts(&error),
            error,
        })
    };
    Box::pin(management_endpoint_wrapper(call, deps, future)).await
}

// created_by/updated_by: the caller's user_id, else the proxy admin name, as _add_team_member reads it
fn actor_name(caller: &UserAPIKeyAuth, proxy_admin_name: &str) -> String {
    let Ok(facts) = LoggingCaller::from_auth(caller) else {
        return proxy_admin_name.to_owned();
    };
    match facts.user_id.as_deref() {
        Some(user_id) if !user_id.is_empty() => user_id.to_owned(),
        Some(_) | None => proxy_admin_name.to_owned(),
    }
}

async fn create(run: &Run<'_>) -> Result<LiteLLMTeamTable, TeamCreateError> {
    let engine = run.engine;
    let parts = wiring::parts(engine)?;
    let now = Utc::now();
    let budget_store = PostgresBudgetStore::new(Arc::clone(parts.store));
    let client = PrismaClient {
        writer: parts.store.as_ref(),
        reader: parts.store.as_ref(),
        availability: &engine.availability,
    };
    let selection = TeamBudgetSelection {
        client,
        clock: wiring::reset_clock(engine, now),
    };
    let writes = TeamBudgetWrites {
        store: &budget_store,
        actor: actor_name(run.caller, engine.proxy_admin_name),
        clock: wiring::reset_clock(engine, now),
    };
    finish(run, &parts, &writes, &selection, now).await
}

async fn finish(
    run: &Run<'_>,
    parts: &wiring::Parts<'_>,
    writes: &TeamBudgetWrites<'_>,
    selection: &TeamBudgetSelection<'_>,
    now: DateTime<Utc>,
) -> Result<LiteLLMTeamTable, TeamCreateError> {
    // the service takes the cipher by reference and the model repository by value, so each call builds its own
    let cipher = engine::fresh_cipher(&run.engine.cipher_settings);
    let users = run.engine.defaults.users();
    let models = ModelRepository::new(
        Some(PrismaClient {
            writer: parts.store.as_ref(),
            reader: parts.store.as_ref(),
            availability: &run.engine.availability,
        }),
        redis_config_change_publisher::<TableError>(None),
        None,
        engine::fresh_cipher(&run.engine.cipher_settings),
    );
    let backend = PostgresTeamCreate {
        store: parts.store.as_ref(),
        cache: run.engine.invalidation.as_deref(),
        member_settings: &run.engine.member_settings,
        member_params: users.params.as_ref(),
        member_budget: selection,
        availability: &run.engine.availability,
        timeout: run.engine.timeout,
    };
    let create_ports = TeamCreatePorts {
        backend: &backend,
        budget_writes: writes,
        budget_ids: &UuidHex,
        users: parts.users.as_ref(),
        cipher: &cipher,
        audit: parts.audit.as_ref(),
    };
    run_service(run, &create_ports, &models, now).await
}

async fn run_service(
    run: &Run<'_>,
    ports: &TeamCreatePorts<'_>,
    models: &ModelRepository<'_>,
    now: DateTime<Utc>,
) -> Result<LiteLLMTeamTable, TeamCreateError> {
    // new_team reads litellm.default_team_params per call, which a stored litellm_settings row sets
    let team_limits = TeamLimitSettings {
        default_team_params: run.engine.defaults.team_params(),
        disable_admin_auto_add: run.engine.disable_admin_auto_add,
    };
    let settings = TeamCreateSettings {
        team_limits: &team_limits,
        legacy_defaults: &run.engine.legacy,
        budget_reset: &run.engine.budget_reset,
        clocks: ResetClocks {
            reset_now: now,
            calendar_now: now,
            calendar_timezone: None,
        },
        timezone_database: &run.engine.database,
        models: Some(models),
        configured: run.engine.catalog.as_ref(),
        metadata_validators: &run.engine.validators,
        metadata_settings: &run.engine.metadata_settings,
        proxy_admin_name: run.engine.proxy_admin_name,
        now,
    };
    create_team(
        ports,
        &settings,
        TeamCreateCall {
            request: run.request,
            caller: run.caller,
            principal: run.principal,
            litellm_changed_by: run.litellm_changed_by,
        },
    )
    .await
}
