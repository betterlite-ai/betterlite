use axum::Json;
use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::effective_user_role;

use crate::auth::auth_identity::AuthContext;
use crate::cache_activity_routes::date::parse_date;
use crate::cache_activity_routes::error::DATABASE_MISSING_ERROR;
use crate::caller_identity::caller_identity;
use crate::spend::totals::responses::detail_error;
use crate::tracing_routes::router::unauthenticated;

use super::aggregate::{activity_report, model_reports, provider_spending};
use super::error::{CaughtError, RequestFailure, Route, caught, request_failure};
use super::query::decode_activity_query;
use super::rows::{ActivityBody, ActivityReport, ModelReport, ProviderSpend};
use super::store::{ActivityScope, ActivityState, ActivityWindow};

// start and end are required strings; both parse before the database check, and a malformed one is the proxy's internal error
fn request_window(raw: &[u8]) -> Result<ActivityWindow, RequestFailure> {
    let query = decode_activity_query(raw);
    let (Some(start_text), Some(end_text)) =
        (query.start_date.as_deref(), query.end_date.as_deref())
    else {
        return Err(RequestFailure::MissingDates);
    };
    let (Some(start), Some(end)) = (parse_date(start_text), parse_date(end_text)) else {
        return Err(RequestFailure::Malformed);
    };
    Ok(ActivityWindow { start, end })
}

// user_api_key_dict.user_role: the two internal roles read their own rows, every other admitted role reads all rows
fn caller_scope(principal: &Principal, route: Route) -> Result<ActivityScope, CaughtError> {
    let identity = caller_identity(principal)?;
    if !effective_user_role(identity.user_role.as_deref()).is_internal_user_role() {
        return Ok(ActivityScope::Global);
    }
    let Some(user_id) = identity.user_id else {
        return Err(CaughtError::MissingUser {
            raised: route.missing_user_status(),
        });
    };
    Ok(ActivityScope::User(user_id))
}

pub(super) async fn activity_respond(
    State(state): State<ActivityState>,
    identity: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = identity else {
        return unauthenticated();
    };
    let window = match request_window(raw_query.unwrap_or_default().as_bytes()) {
        Ok(window) => window,
        Err(failure) => return request_failure(failure),
    };
    let Some(store) = state.store.as_deref() else {
        return detail_error(Route::Activity.caught_status(), DATABASE_MISSING_ERROR);
    };
    let scope = match caller_scope(&context.principal, Route::Activity) {
        Ok(scope) => scope,
        Err(error) => return caught(Route::Activity, error),
    };
    match store.activity(&scope, &window).await {
        Ok(None) => Json(Vec::<ActivityReport>::new()).into_response(),
        Ok(Some(rows)) => match activity_report(&rows) {
            Ok(report) => Json(ActivityBody::Report(report)).into_response(),
            Err(error) => caught(Route::Activity, CaughtError::Aggregate(error)),
        },
        Err(error) => caught(Route::Activity, CaughtError::Store(error)),
    }
}

pub(super) async fn model_activity_respond(
    State(state): State<ActivityState>,
    identity: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = identity else {
        return unauthenticated();
    };
    let window = match request_window(raw_query.unwrap_or_default().as_bytes()) {
        Ok(window) => window,
        Err(failure) => return request_failure(failure),
    };
    let Some(store) = state.store.as_deref() else {
        return detail_error(Route::ModelActivity.caught_status(), DATABASE_MISSING_ERROR);
    };
    let scope = match caller_scope(&context.principal, Route::ModelActivity) {
        Ok(scope) => scope,
        Err(error) => return caught(Route::ModelActivity, error),
    };
    match store.model_activity(&scope, &window).await {
        Ok(None) => Json(Vec::<ModelReport>::new()).into_response(),
        Ok(Some(rows)) => match model_reports(&rows) {
            Ok(reports) => Json(reports).into_response(),
            Err(error) => caught(Route::ModelActivity, CaughtError::Aggregate(error)),
        },
        Err(error) => caught(Route::ModelActivity, CaughtError::Store(error)),
    }
}

pub(super) async fn provider_spend_respond(
    State(state): State<ActivityState>,
    identity: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = identity else {
        return unauthenticated();
    };
    let window = match request_window(raw_query.unwrap_or_default().as_bytes()) {
        Ok(window) => window,
        Err(failure) => return request_failure(failure),
    };
    let Some(store) = state.store.as_deref() else {
        return detail_error(Route::Provider.caught_status(), DATABASE_MISSING_ERROR);
    };
    let scope = match caller_scope(&context.principal, Route::Provider) {
        Ok(scope) => scope,
        Err(error) => return caught(Route::Provider, error),
    };
    let rows = match store.provider_spend(&scope, &window).await {
        Ok(None) => return Json(Vec::<ProviderSpend>::new()).into_response(),
        Ok(Some(rows)) => rows,
        Err(error) => return caught(Route::Provider, CaughtError::Store(error)),
    };
    match provider_spending(&rows, state.deployments.as_deref()) {
        Ok(spending) => Json(spending).into_response(),
        Err(error) => caught(Route::Provider, CaughtError::ProviderSpend(error)),
    }
}
