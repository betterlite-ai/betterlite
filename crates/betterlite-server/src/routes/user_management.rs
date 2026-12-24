use self::enrollment::RequestEnrollment;
use self::error::{RouteError, exception, status_code};
use super::team_member_writes::NativeEnrollment;
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{denial_response, unauthenticated};
use crate::routes::customer_validation::{contract_message, decode_json, validation_error};
use crate::state::{ServerState, auth_key_validation::Installed};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_management::default_user_teams::enrollment::ConfiguredDefaultTeams;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use betterlite_server_management::object_permissions::update::set_object_permission;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::user_fields::duplicates::PostgresDuplicateLookup;
use betterlite_server_management::user_fields::membership::TeamMemberAdder;
use betterlite_server_management::user_fields::projections::PostgresUserTeams;
use betterlite_server_management::user_management::error::CreateError;
use betterlite_server_management::user_management::fields::Fields;
use betterlite_server_management::user_management::{
    CreateEffects, CreateRun, CreateSettings, new_user,
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use std::sync::{Arc, Mutex, PoisonError};
use tokio_util::task::TaskTracker;

mod enrollment;
mod error;
mod generation;
mod hook;
mod input;
pub(in crate::routes) mod mailer;
mod organizations;
mod tests;

pub(crate) struct Engine {
    pub(crate) server: Arc<ServerState>,
    pub(crate) store: Option<Arc<PostgresStore>>,
    pub(crate) teams: Arc<NativeEnrollment>,
    pub(crate) audit: Option<Arc<AuditEventSink>>,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (teams, audit) = super::team_member_writes::enrollment(state);
    install_defaults(state, Arc::<NativeEnrollment>::clone(&teams));
    let engine = Engine {
        server: Arc::clone(state),
        store: cli_writer_store(state),
        teams,
        audit,
    };
    Router::new()
        .route("/user/new", post(create))
        .with_state(Arc::new(engine))
}

fn install_defaults(state: &Arc<ServerState>, adder: Arc<dyn TeamMemberAdder>) {
    let Some(current) = state
        .auth_key_validation
        .user_lookup(state, Some(&state.auth_key_lookup.tasks))
    else {
        return;
    };
    let lookup = UserLookup {
        cache: Arc::clone(&current.cache),
        store: current.store.clone(),
        cadence: Arc::clone(&current.cadence),
        db_cache_expiry: current.db_cache_expiry,
        budget_reset: Arc::clone(&current.budget_reset),
        enrollment: Arc::new(ConfiguredDefaultTeams {
            settings: state.config.sections.default_user_teams.clone(),
            adder,
        }),
        tasks: current.tasks.clone(),
        defaults: current.defaults.clone(),
        redactor: Arc::clone(&current.redactor),
    };
    *state
        .auth_key_validation
        .users
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Installed::Ready(Arc::new(lookup));
}

pub(crate) async fn create(
    State(engine): State<Arc<Engine>>,
    authenticated: Option<Extension<AuthContext>>,
    token: Option<Extension<UserAPIKeyAuth>>,
    Extension(tasks): Extension<TaskTracker>,
    body: Bytes,
) -> Response {
    let source = if let Some(Extension(context)) = authenticated {
        context.principal.source_key.0
    } else if let Some(Extension(auth)) = token {
        Some(auth)
    } else {
        return unauthenticated();
    };
    let value = match decode_json(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let request = match NewUserRequest::from_value(&value) {
        Ok(request) => request,
        Err(error) => return validation_error("value_error", contract_message(error)),
    };
    match wrapped(&engine, &request, source.as_ref(), &tasks).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => denial_response(&exception(&engine.server, &error)),
    }
}

async fn wrapped(
    engine: &Arc<Engine>,
    request: &NewUserRequest,
    source: Option<&UserAPIKeyAuth>,
    tasks: &TaskTracker,
) -> Result<Fields, CreateError<RouteError>> {
    let auth = default_management_auth(source)
        .map_err(|error| CreateError::Effect(RouteError::Authentication(error)))?;
    let limits = ApiLimits::default();
    let none = NoEffects;
    let deps = no_effect_deps(
        &engine.server.config.sections.request_body,
        &limits,
        &none,
        &auth,
    );
    let call = ManagementCall {
        function_name: "new_user",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source,
        parent_otel_span: None,
        http_request: None,
    };
    Box::pin(management_endpoint_wrapper(call, deps, async {
        engine
            .create_user(request, &auth, tasks)
            .await
            .map_err(|error| ManagementFailure {
                exception: failure_facts("ProxyException", error.to_string(), status_code(&error)),
                error,
            })
    }))
    .await
}

impl Engine {
    async fn create_user(
        self: &Arc<Self>,
        request: &NewUserRequest,
        auth: &UserAPIKeyAuth,
        tasks: &TaskTracker,
    ) -> Result<Fields, CreateError<RouteError>> {
        let effects = Effects {
            engine: self,
            store: self.store.as_deref().ok_or(CreateError::NoDatabase)?,
            tasks,
        };
        effects.run(request, auth).await
    }
}

pub(crate) struct Effects<'call> {
    pub(crate) engine: &'call Arc<Engine>,
    pub(crate) store: &'call PostgresStore,
    pub(crate) tasks: &'call TaskTracker,
}
impl Effects<'_> {
    async fn run(
        &self,
        request: &NewUserRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<Fields, CreateError<RouteError>> {
        let caller = CreateCaller::from_auth(auth)
            .map_err(|error| CreateError::Effect(RouteError::Caller(error)))?;
        let config = &self.engine.server.config.sections;
        let zones = TimeZoneDatabase::from_env();
        let now = Utc::now();
        let enrollment = RequestEnrollment {
            inner: &self.engine.teams,
            proxy: Mutex::new(None),
        };
        let run = CreateRun {
            effects: self,
            duplicates: Some(&PostgresDuplicateLookup { store: self.store }),
            team_rows: &PostgresUserTeams { store: self.store },
            team_adder: &enrollment,
            org_adder: self,
            auth,
            caller: &caller,
            settings: CreateSettings {
                fields: &config.user_fields,
                defaults: config
                    .auth_user_lookup
                    .default_internal_user_params
                    .as_ref(),
                teams: &config.default_user_teams,
                reset: &config.budget_reset,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
                zones: &zones,
            },
        };
        let created = new_user(&run, request).await;
        enrollment.finish(created)
    }
}

#[async_trait]
impl CreateEffects for Effects<'_> {
    type Error = RouteError;
    async fn object_permission(&self, fields: &mut Fields) -> Result<(), RouteError> {
        let availability = Availability::default();
        set_object_permission(
            fields,
            Some(PrismaClient {
                writer: self.store,
                reader: self.store,
                availability: &availability,
            }),
            &[],
        )
        .await?;
        Ok(())
    }
    async fn generate_user(&self, fields: &Fields) -> Result<Fields, RouteError> {
        generation::generate(&self.engine.server, self.store, fields).await
    }
    fn schedule_hook(&self, request: &NewUserRequest, response: &Fields, auth: &UserAPIKeyAuth) {
        hook::schedule(self.engine, request, response, auth, self.tasks);
    }
}
