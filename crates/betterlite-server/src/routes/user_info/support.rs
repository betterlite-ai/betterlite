use std::panic::Location;
use std::sync::Arc;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::messages_token_route::DetailBody;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_info::spend::{DatabaseSpend, OwnedDurations};
use betterlite_server_management::user_contracts::decode_user_info_query;
use betterlite_server_management::user_info::UserInfoRequest;
use betterlite_server_management::user_info::error::UserInfoError;
use betterlite_server_management::user_info::source::postgres::PostgresUserInfoStore;
use betterlite_server_management::user_info::teams::LegacyTeamList;
use betterlite_server_management::user_info::{v1, v2};
use chrono::Utc;
use form_urlencoded::parse;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;
use tokio_util::task::TaskTracker;

use super::{Projection, RouteResponse};
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::denial_response;
use crate::management_effects::wrapper::{ManagementCall, ManagementFailure};
use crate::state::ServerState;

// Starlette binds the query parameter with a plus read as a space, then B2334 reparses only a space-bearing value.
#[cfg_attr(test, mutants::skip)]
pub(super) fn decoded_user_id(raw: Option<&str>) -> Option<String> {
    let query = raw.unwrap_or_default();
    let supplied = query_values(query).get("user_id").cloned();
    decode_user_info_query(query, supplied.as_deref())
}

#[cfg_attr(test, mutants::skip)]
fn query_values(query: &str) -> IndexMap<String, String> {
    parse(query.as_bytes()).into_owned().collect()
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

// the management call each route hands the wrapper; user info reads nothing from the request body
#[cfg_attr(test, mutants::skip)]
pub(super) fn management_call(
    function_name: &'static str,
    source_key: Option<&UserAPIKeyAuth>,
) -> ManagementCall<'_> {
    ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key,
        parent_otel_span: None,
        http_request: None,
    }
}

pub(super) struct Outcome<'route> {
    pub(super) server: &'route ServerState,
    pub(super) database: Option<&'route Arc<PostgresStore>>,
    pub(super) lookup: Option<&'route UserLookup>,
    pub(super) auth: &'route UserAPIKeyAuth,
    pub(super) tasks: &'route TaskTracker,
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
    outcome: Outcome<'_>,
    projection: Projection,
) -> Result<RouteResponse, ManagementFailure<Response>> {
    let store = outcome.database.map(|database| PostgresUserInfoStore {
        store: database.as_ref(),
    });
    let durations = OwnedDurations {
        zones: TimeZoneDatabase::from_env(),
    };
    let runtime = BudgetRuntime {
        durations: &durations,
        now: Utc::now(),
    };
    let spend = spend_cache(outcome.database, outcome.tasks)
        .map_err(|error| failure(outcome.server, &error))?;
    let response = match projection {
        Projection::V1 => RouteResponse::V1(
            v1::user_info(
                store.as_ref(),
                &outcome.team_service(),
                spend.as_ref(),
                runtime,
                outcome.request,
            )
            .await
            .map_err(|error| failure(outcome.server, &error))?,
        ),
        Projection::V2 => RouteResponse::V2(
            v2::user_info_v2(store.as_ref(), spend.as_ref(), runtime, outcome.request)
                .await
                .map_err(|error| failure(outcome.server, &error))?,
        ),
    };
    Ok(response)
}

// B3005 reads the limiter's dual cache; the route's DatabaseSpend is that cache.
#[cfg_attr(test, mutants::skip)]
fn spend_cache(
    database: Option<&Arc<PostgresStore>>,
    tasks: &TaskTracker,
) -> Result<Option<DatabaseSpend>, UserInfoError> {
    let Some(database) = database else {
        return Ok(None);
    };
    let parser: Arc<dyn DurationParser + Send + Sync> = Arc::new(OwnedDurations {
        zones: TimeZoneDatabase::from_env(),
    });
    DatabaseSpend::new(database.as_ref().clone(), parser, tasks.clone())
        .map(Some)
        .map_err(|error| UserInfoError::Build(error.to_string()))
}

// Every user-info error keeps LiteLLM's classes: an HTTPException detail, or an ordinary exception text.
#[cfg_attr(test, mutants::skip)]
pub(super) fn failure(server: &ServerState, error: &UserInfoError) -> ManagementFailure<Response> {
    let message = error.to_string();
    let caught = match error.http_status() {
        Some(status_code) => CaughtException::Http(HttpFailure {
            status_code,
            detail: message.clone(),
        }),
        None => CaughtException::Failure(FailureFacts {
            message: &message,
            exception_type: "internal_server_error",
            status_code: None,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    };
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
