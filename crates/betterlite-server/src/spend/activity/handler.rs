use axum::Json;
use axum::extract::{Extension, OriginalUri, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::effective_user_role;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::cache_activity_routes::date::parse_date;
use crate::cache_activity_routes::error::DATABASE_MISSING_ERROR;
use crate::caller_identity::caller_identity;
use crate::spend::totals::responses::detail_error;
use crate::tracing_routes::router::unauthenticated;

use super::aggregate::{AggregateError, activity_report, model_reports, provider_spending};
use super::error::{CaughtError, RequestFailure, Route, RouteFailure, request_failure};
use super::query::decode_activity_query;
use super::store::{ActivityScope, ActivityState, ActivityStoreError, ActivityWindow};
use super::{ACTIVITY_PATH, MODEL_ACTIVITY_PATH, PROVIDER_PATH};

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

// the path picks the route; a missing identity and the two date failures answer before the database check
fn prepare(
    identity: Option<Extension<AuthContext>>,
    raw_query: Option<String>,
    path: &str,
) -> Result<(Route, ActivityWindow, Principal), RouteFailure> {
    let route = match path {
        ACTIVITY_PATH => Route::Activity,
        MODEL_ACTIVITY_PATH => Route::ModelActivity,
        PROVIDER_PATH => Route::Provider,
        _ => return Err(RouteFailure::from(StatusCode::NOT_FOUND.into_response())),
    };
    let Some(Extension(context)) = identity else {
        return Err(RouteFailure::from(unauthenticated()));
    };
    let window = match request_window(raw_query.unwrap_or_default().as_bytes()) {
        Ok(window) => window,
        Err(failure) => return Err(request_failure(failure)),
    };
    Ok((route, window, context.principal))
}

pub(super) async fn respond(
    State(state): State<ActivityState>,
    identity: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, RouteFailure> {
    let (route, window, principal) = prepare(identity, raw_query, uri.path())?;
    let Some(store) = state.store.as_deref() else {
        return Err(RouteFailure::from(detail_error(
            route.caught_status(),
            DATABASE_MISSING_ERROR,
        )));
    };
    let scope = match caller_scope(&principal, route) {
        Ok(scope) => scope,
        Err(error) => {
            return Err(RouteFailure::from(detail_error(
                route.caught_status(),
                &error.to_string(),
            )));
        }
    };
    match route {
        Route::Activity => Ok(report_response(
            store.activity(&scope, &window).await,
            route,
            |rows| activity_report(rows).map_err(CaughtError::from),
        )),
        Route::ModelActivity => Ok(report_response(
            store.model_activity(&scope, &window).await,
            route,
            |rows| model_reports(rows).map_err(CaughtError::from),
        )),
        Route::Provider => Ok(report_response(
            store.provider_spend(&scope, &window).await,
            route,
            |rows| provider_spending(rows, state.deployments.as_deref()).map_err(CaughtError::from),
        )),
    }
}

// the store's rows through the route's report builder; a None answer is an empty array, not the empty aggregate
fn report_response<T, R, F>(
    result: Result<Option<Vec<T>>, ActivityStoreError>,
    route: Route,
    render: F,
) -> Response
where
    R: Serialize,
    F: FnOnce(&[T]) -> Result<R, CaughtError>,
{
    match result {
        Ok(None) => Json(Vec::<R>::new()).into_response(),
        Ok(Some(rows)) => match render(&rows) {
            Ok(report) => Json(report).into_response(),
            Err(error) => detail_error(route.caught_status(), &error.to_string()),
        },
        Err(error) => detail_error(
            route.caught_status(),
            &CaughtError::Store(error).to_string(),
        ),
    }
}
