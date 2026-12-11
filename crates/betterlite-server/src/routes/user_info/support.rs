use std::panic::Location;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_token_route::DetailBody;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::user_contracts::decode_user_info_query;
use betterlite_server_management::user_info::UserInfoRequest;
use betterlite_server_management::user_info::error::UserInfoError;
use betterlite_server_management::user_info::source::UserInfoStore;
use betterlite_server_management::user_info::teams::LegacyTeamList;
use betterlite_server_management::user_info::{v1, v2};
use chrono::{DateTime, Utc};
use form_urlencoded::parse;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio_util::task::TaskTracker;

use super::usage;
use super::{Projection, RouteResponse, SpanTransport};
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{denial_response, unauthenticated};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use crate::management_payload::otel_span::ManagementSpanDeps;
use crate::shadow_evaluation::pipeline::JobSpendReader;
use crate::state::ServerState;

// Starlette binds the query parameter with a plus read as a space, then B2334 reparses only a space-bearing value.
#[cfg_attr(test, mutants::skip)]
pub(super) fn decoded_user_id(raw: Option<&str>) -> Option<String> {
    let query = raw.unwrap_or_default();
    let values: IndexMap<String, String> = parse(query.as_bytes()).into_owned().collect();
    decode_user_info_query(query, values.get("user_id").map(String::as_str))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn user_info_request(
    user_id: Option<String>,
    auth: &UserAPIKeyAuth,
    server: &ServerState,
) -> Result<UserInfoRequest, UserInfoError> {
    let master_hash = server
        .config
        .general_settings
        .master_key
        .as_ref()
        .map(|key| hash_token(key.expose_secret()));
    let disable = server.config.sections.user_info.disable_master_key_return;
    Ok(UserInfoRequest::new(user_id, auth)?.with_master_key(master_hash, disable))
}

// The caller, the wrapper's default key and the projection's authenticated request, resolved once.
pub(super) struct RouteInputs {
    pub(super) source_key: Option<UserAPIKeyAuth>,
    pub(super) default_auth: UserAPIKeyAuth,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) request: UserInfoRequest,
}

// LiteLLM's decorator authenticates the caller; the endpoint then resolves user_id and the master-key fallback.
#[cfg_attr(test, mutants::skip)]
pub(super) fn route_inputs(
    caller: Option<Extension<AuthContext>>,
    raw: Option<&str>,
    server: &ServerState,
) -> Result<RouteInputs, Box<Response>> {
    let Some(Extension(context)) = caller else {
        return Err(Box::new(unauthenticated()));
    };
    let source_key = context.principal.source_key.0;
    let default_auth = default_management_auth(source_key.as_ref())
        .map_err(|error| Box::new(validation_error(&error.to_string())))?;
    let auth = source_key.clone().unwrap_or_else(|| default_auth.clone());
    let request = user_info_request(decoded_user_id(raw), &auth, server)
        .map_err(|error| Box::new(failure(server, &error).error))?;
    Ok(RouteInputs {
        source_key,
        default_auth,
        auth,
        request,
    })
}

pub(super) struct Outcome<'route> {
    pub(super) server: &'route ServerState,
    pub(super) database: Option<&'route Arc<PostgresStore>>,
    pub(super) store: Option<&'route dyn UserInfoStore>,
    pub(super) lookup: Option<&'route UserLookup>,
    pub(super) counters: Option<Arc<dyn JobSpendReader>>,
    pub(super) auth: &'route UserAPIKeyAuth,
    pub(super) tasks: &'route TaskTracker,
    pub(super) durations: &'route Arc<dyn DurationParser + Send + Sync>,
    pub(super) now: DateTime<Utc>,
    pub(super) request: &'route UserInfoRequest,
    pub(super) availability: Availability,
}

impl Outcome<'_> {
    // the B813 service V1 reads teams from, sharing the route's database and replica flags
    #[cfg_attr(test, mutants::skip)]
    fn team_service(&self) -> LegacyTeamList<'_> {
        LegacyTeamList {
            lookup: self.lookup,
            caller: self.auth,
            client: self.database.map(|database| PrismaClient {
                writer: database.as_ref(),
                reader: database.as_ref(),
                availability: &self.availability,
            }),
        }
    }
}

// The projections share the store, the spend cache and the budget clock; only V1 builds a team service.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn projection_outcome(
    outcome: &Outcome<'_>,
    projection: Projection,
) -> Result<RouteResponse, UserInfoError> {
    let runtime = BudgetRuntime {
        durations: outcome.durations.as_ref(),
        now: outcome.now,
    };
    let spend = usage::spend_cache(
        outcome.database,
        outcome.counters.clone(),
        outcome.durations,
        outcome.tasks,
    )?;
    let response = match projection {
        Projection::V1 => RouteResponse::V1(
            v1::user_info(
                outcome.store,
                &outcome.team_service(),
                spend.as_ref(),
                runtime,
                outcome.request,
            )
            .await?,
        ),
        Projection::V2 => RouteResponse::V2(Box::new(
            v2::user_info_v2(outcome.store, spend.as_ref(), runtime, outcome.request).await?,
        )),
    };
    Ok(response)
}

// The wrapper owns the hook dispatch: build its call and deps, then map its outcome to the response.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn run_projection(
    outcome: &Outcome<'_>,
    inputs: &RouteInputs,
    management: Option<&SpanTransport>,
    projection: Projection,
    parent: Option<&LiveSpan>,
) -> Response {
    let body_settings = &outcome.server.config.sections.request_body;
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = ManagementDeps {
        alert: Option::<&NoEffects>::None,
        span: ManagementSpanDeps {
            transport: management,
            otel_v2_enabled: outcome.server.callback_loggers.otel_v2_enabled,
            body_settings,
            limits: &limits,
        },
        cache: &effects,
        default_auth: &inputs.default_auth,
        clock: Arc::new(SystemClock),
    };
    let call = ManagementCall {
        function_name: projection.function_name(),
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: inputs.source_key.as_ref(),
        parent_otel_span: parent,
        http_request: None,
    };
    let handler = async {
        projection_outcome(outcome, projection)
            .await
            .map_err(|error| failure(outcome.server, &error))
    };
    match Box::pin(management_endpoint_wrapper(call, deps, handler)).await {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

// Every user-info error keeps LiteLLM's classes: an HTTPException detail, or an ordinary exception text.
#[cfg_attr(test, mutants::skip)]
pub(super) fn failure(server: &ServerState, error: &UserInfoError) -> ManagementFailure<Response> {
    let message = error.to_string();
    let location = Location::caller();
    let caught = error.http_status().map_or_else(
        || {
            CaughtException::Failure(FailureFacts {
                message: &message,
                exception_type: "internal_server_error",
                status_code: None,
                param: None,
                database_error: None,
                location,
            })
        },
        |status_code| {
            CaughtException::Http(HttpFailure {
                status_code,
                detail: message.clone(),
            })
        },
    );
    let exception =
        handle_exception_on_proxy(caught, None, &*server.proxy_diagnostics.notices, None);
    let facts = failure_facts("Exception", message, None);
    ManagementFailure {
        exception: facts,
        error: denial_response(&exception),
    }
}

// FastAPI's RequestValidationError carries a list under detail; betterlite reports the one message.
#[cfg_attr(test, mutants::skip)]
pub(super) fn validation_error(detail: &str) -> Response {
    let body = DetailBody {
        detail: detail.to_owned(),
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
