use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use betterlite_server_spend::key_spend_reset::error::KeySpendResetError;
use betterlite_server_spend::key_spend_reset::eviction::AuthEviction;
use betterlite_server_spend::key_spend_reset::ports::KeyRows;
use betterlite_server_spend::key_spend_reset::postgres::PostgresKeyRows;
use betterlite_server_spend::key_spend_reset::record::ResetSpendResponse;
use betterlite_server_spend::key_spend_reset::service::{KeySpendReset, ResetCall, SystemClock};
use betterlite_server_spend::key_spend_reset::teams::TeamLookupTeams;
use betterlite_server_spend::key_spend_reset::value::reset_request;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::http::{CHANGED_BY_HEADER, authenticate, management_call, management_deps};
use super::reset_errors;
use super::wiring::Collaborators;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, ModelError, authentication_error};
use crate::key_fields::decode::decode_key_request;
use crate::management_effects::wrapper::{
    ManagementFailure, NoEffects, management_endpoint_wrapper,
};
use crate::state::auth_key_lookup::SharedCacheEviction;

const FUNCTION_NAME: &str = "reset_key_spend_fn";

// One POST /key/{key:path}/reset_spend: the path target, the caller and the raw body.
pub(super) struct Call<'call> {
    pub(super) tasks: &'call TaskTracker,
    pub(super) key: &'call str,
    pub(super) headers: &'call HeaderMap,
    pub(super) body: &'call Bytes,
}

// The route runs FastAPI's request validation, B052's auth and B865's wrapper, then reset_key_spend_fn itself.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn respond(
    state: &Arc<Collaborators>,
    context: Option<Extension<AuthContext>>,
    call: &Call<'_>,
) -> Response {
    let Some((auth, _principal)) = authenticate(context) else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let reset_to = match reset_amount(state, call.body) {
        Ok(amount) => amount,
        Err(response) => return *response,
    };
    // B052's management auth can carry caller fields that do not parse as a TeamCaller; the source reads them as fields.
    let caller = match TeamCaller::try_from(&auth) {
        Ok(caller) => caller,
        Err(error) => return reset_errors::detail(error.status(), true, error.to_string()),
    };
    let changed_by = call
        .headers
        .get(CHANGED_BY_HEADER)
        .and_then(|header| header.to_str().ok());
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let deps = management_deps(state, &auth, &body_settings, &limits);
    let future = reset_handler(state, call, &caller, reset_to, changed_by);
    let handler = async move { future.await.map_err(|failure| *failure) };
    match Box::pin(management_endpoint_wrapper::<
        ResetSpendResponse,
        Response,
        _,
        NoEffects,
        NoEffects,
        SharedCacheEviction,
    >(management_call(FUNCTION_NAME, &auth), deps, handler))
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

// ResetSpendRequest's field validator answers before the handler reads the key or the caller.
#[cfg_attr(test, mutants::skip)]
fn reset_amount(state: &Collaborators, body: &Bytes) -> Result<Decimal, Box<Response>> {
    let value = match decode_key_request(body) {
        Ok(value) => value,
        Err(error) => {
            return Err(Box::new(
                ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
                    .into_response(),
            ));
        }
    };
    reset_request(&value.json)
        .map_err(|error| Box::new(reset_errors::render(state.server.as_ref(), error)))
}

// reset_key_spend_fn's HTTPException handling over the service call: the facts its failure span carries and the response it raises.
#[cfg_attr(test, mutants::skip)]
async fn reset_handler(
    collabs: &Collaborators,
    call: &Call<'_>,
    caller: &TeamCaller,
    reset_to: Decimal,
    changed_by: Option<&str>,
) -> Result<ResetSpendResponse, Box<ManagementFailure<Response>>> {
    perform_reset(collabs, call, caller, reset_to, changed_by)
        .await
        .map_err(|error| {
            Box::new(ManagementFailure {
                exception: reset_errors::facts(&error),
                error: reset_errors::render(collabs.server.as_ref(), error),
            })
        })
}

// reset_key_spend_fn over the collaborators B779 already composed: the writer pool, the invalidation tiers and the team lookup.
#[cfg_attr(test, mutants::skip)]
async fn perform_reset(
    collabs: &Collaborators,
    call: &Call<'_>,
    caller: &TeamCaller,
    reset_to: Decimal,
    changed_by: Option<&str>,
) -> Result<ResetSpendResponse, KeySpendResetError> {
    let server = collabs.server.as_ref();
    let Some(invalidation) = collabs.invalidation.as_deref() else {
        return Err(KeySpendResetError::NoDatabase);
    };
    let deadline = server.config.sections.database_failures.deadline_seconds;
    let teams = collabs
        .database
        .as_ref()
        .map_or_else(empty_team_lookup, |stores| {
            team_lookup(&stores.writer, deadline, call.tasks.clone())
        });
    let lookup = TeamLookupTeams { lookup: &teams };
    let rows = collabs.database.as_ref().map(|stores| PostgresKeyRows {
        store: &stores.writer,
    });
    let eviction = AuthEviction { invalidation };
    let clock = SystemClock;
    let timezone = TimeZoneDatabase::from_env();
    let reset = KeySpendReset {
        rows: rows.as_ref().map(|row| -> &dyn KeyRows { row }),
        teams: &lookup,
        spend: invalidation.spend.as_ref(),
        transport: invalidation.transport.as_ref(),
        eviction: &eviction,
        clock: &clock,
        timezone: &timezone,
    };
    reset
        .reset(
            caller,
            &ResetCall {
                key: call.key,
                reset_to,
                changed_by,
            },
        )
        .await
}
