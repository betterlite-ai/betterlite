use std::collections::BTreeMap;
use std::num::TryFromIntError;
use std::panic::Location;
use std::sync::Arc;

use axum::Json;
use axum::extract::{MatchedPath, Path, Query, State};
use axum::response::{IntoResponse, Response};
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_error::envelope::DetailBody;
use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use betterlite_server_guardrails::guardrails::usage_projections::{
    response::{EMPTY_OVERVIEW, UsageOverviewResponse},
    window::{UsageWindow, UsageWindowError, resolve_usage_window},
};
use betterlite_server_ops::tool_reports::logs::log_pagination;
use chrono::{NaiveDateTime, ParseError};
use http::{StatusCode, Uri, request::Parts};
use tokio_postgres::Error as QueryError;

use super::models::{UsageDetailResponse, UsageLogsResponse};
use super::pages::{self, Filter};
use super::repository::periods;
use super::{Dashboard, Database, POLICIES, Scope};
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::denial_response;
use crate::error_handlers::request::ErrorRequest;
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};

type Params = BTreeMap<String, String>;
type Reply<T> = Result<Json<T>, Response>;

#[derive(Debug, thiserror::Error)]
pub(super) enum UsageError {
    #[error("Prisma client not initialized")]
    Unavailable,
    #[error("Guardrail not found")]
    Unknown,
    #[error(transparent)]
    Window(#[from] UsageWindowError),
    #[error("{0}")]
    Database(#[from] DbError),
    #[error("{0}")]
    Query(#[from] QueryError),
    #[error("{0}")]
    Date(#[from] ParseError),
    #[error("{0}")]
    Size(#[from] TryFromIntError),
    #[error("invalid ISO date for {0}")]
    LogDate(&'static str),
}

impl UsageError {
    const fn http_status(&self) -> Option<StatusCode> {
        match self {
            Self::Window(error) => Some(error.status_code()),
            Self::Unknown => Some(StatusCode::NOT_FOUND),
            Self::Unavailable => Some(StatusCode::INTERNAL_SERVER_ERROR),
            Self::Database(_)
            | Self::Query(_)
            | Self::Date(_)
            | Self::LogDate(_)
            | Self::Size(_) => None,
        }
    }

    fn response(self, state: &Dashboard, parts: &Parts) -> Response {
        let detail = self.to_string();
        if let Some(status) = self.http_status() {
            return (status, Json(DetailBody { detail })).into_response();
        }
        let settings = &state.server.config.sections.error_body_call_id;
        let request = ErrorRequest {
            method: &parts.method,
            path: parts.uri.path(),
            headers: &parts.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: state.server.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: settings.include_call_id_in_error_body,
        };
        let error = if let Self::Query(driver) = self {
            Self::Database(backend(driver))
        } else {
            self
        };
        let outage = error.outage();
        let failure = UnhandledFailure {
            exception_type: "UsageError",
            message: &detail,
            cause: Some(match &outage {
                Some(fault) => fault,
                None => &error,
            }),
        };
        unhandled_error_response(request, &failure)
    }

    fn outage(&self) -> Option<DatabaseFault> {
        let Self::Database(error) = self else {
            return None;
        };
        let (error_type, message) = if is_native_transport_error(error) {
            (ErrorType::Connect, error.to_string())
        } else {
            let (DbError::SqlState { source, .. }
            | DbError::Backend { source }
            | DbError::UniqueViolation { source, .. }) = error
            else {
                return None;
            };
            let text = source.driver.as_db_error()?.message();
            if !text.to_ascii_lowercase().contains(STALE_PLAN_MARKER) {
                return None;
            }
            // Only the marker is needed for the shared classifier. Keep driver details private.
            (ErrorType::RawQuery, STALE_PLAN_MARKER.to_owned())
        };
        Some(DatabaseFault {
            error_type,
            message,
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        })
    }
}

impl Dashboard {
    fn window(&self, params: &Params) -> Result<UsageWindow, UsageError> {
        Ok(resolve_usage_window(
            params.get("start_date").map(String::as_str),
            params.get("end_date").map(String::as_str),
            (self.now)(),
        )?)
    }

    #[track_caller]
    pub(super) fn proxy(&self, error: &UsageError) -> Response {
        let message = error.to_string();
        let caught = if let Some(status) = error.http_status() {
            CaughtException::Http(HttpFailure {
                status_code: status.as_u16(),
                detail: message,
            })
        } else {
            CaughtException::Failure(FailureFacts {
                message: &message,
                exception_type: "UsageError",
                status_code: None,
                param: None,
                database_error: None,
                location: Location::caller(),
            })
        };
        denial_response(&handle_exception_on_proxy(
            caught,
            None,
            &*self.server.proxy_diagnostics.notices,
            None,
        ))
    }
}

pub(super) async fn overview(
    State(state): State<Arc<Dashboard>>,
    path: MatchedPath,
    Query(params): Query<Params>,
    parts: Parts,
) -> Reply<UsageOverviewResponse> {
    let Some(db) = state.database.as_ref() else {
        return Ok(Json(EMPTY_OVERVIEW.clone()));
    };
    let window = state
        .window(&params)
        .map_err(|error| error.response(&state, &parts))?;
    let scope = if path.as_str() == POLICIES {
        Scope::Policies
    } else {
        Scope::Guardrails
    };
    let catalog = state
        .catalog(db, scope)
        .await
        .map_err(|error| state.proxy(&error))?;
    let data = periods(db, scope, &window, &[])
        .await
        .map_err(|error| state.proxy(&error))?;
    Ok(Json(data.overview(&catalog)))
}

pub(super) async fn detail(
    State(state): State<Arc<Dashboard>>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    parts: Parts,
) -> Reply<UsageDetailResponse> {
    read_detail(&state, &id, &params)
        .await
        .map(Json)
        .map_err(|error| error.response(&state, &parts))
}

async fn read_detail(
    state: &Dashboard,
    id: &str,
    params: &Params,
) -> Result<UsageDetailResponse, UsageError> {
    let db = state.database.as_ref().ok_or(UsageError::Unavailable)?;
    let window = state.window(params)?;
    let record = state.lookup(db, id).await?.ok_or(UsageError::Unknown)?;
    let ids: Vec<_> = record
        .guardrail_name
        .as_deref()
        .into_iter()
        .chain([id])
        .filter(|key| !key.is_empty())
        .collect();
    let data = periods(db, Scope::Guardrails, &window, &ids).await?;
    Ok(data.detail(&record))
}

pub(super) async fn logs(
    State(state): State<Arc<Dashboard>>,
    uri: Uri,
    Query(params): Query<Params>,
) -> Reply<UsageLogsResponse> {
    let page = log_pagination(uri.query().unwrap_or_default().as_bytes())
        .map_err(IntoResponse::into_response)?;
    let mut output = UsageLogsResponse {
        logs: Vec::new(),
        total: 0,
        page: page.page,
        page_size: page.page_size,
    };
    let Some(db) = state.database.as_ref() else {
        return Ok(Json(output));
    };
    if params.contains_key("guardrail_id") || params.contains_key("policy_id") {
        let filter = state
            .filter(db, &params)
            .await
            .map_err(|error| state.proxy(&error))?;
        let action = params.get("action").map(String::as_str);
        pages::logs(db, &filter, action, &mut output)
            .await
            .map_err(|error| state.proxy(&error))?;
    }
    Ok(Json(output))
}

impl Dashboard {
    async fn filter<'query>(
        &self,
        db: &Database,
        params: &'query Params,
    ) -> Result<Filter<'query>, UsageError> {
        let mut ids = Vec::new();
        if let Some(key) = params.get("guardrail_id") {
            ids.push(key.clone());
            let record = self.lookup(db, key).await?;
            if let Some(name) = record
                .and_then(|row| row.guardrail_name)
                .filter(|name| !name.is_empty())
                .filter(|name| name != key)
            {
                ids.push(name);
            }
        }
        Ok(Filter {
            ids,
            policy: params.get("policy_id").map(String::as_str),
            start: bound(params, "start_date", "T00:00:00+00:00")?,
            end: bound(params, "end_date", "T23:59:59+00:00")?,
        })
    }
}

fn bound(
    params: &Params,
    key: &'static str,
    suffix: &str,
) -> Result<Option<NaiveDateTime>, UsageError> {
    let Some(raw) = params.get(key) else {
        return Ok(None);
    };
    let mut value = raw.trim().to_owned();
    if !value.contains('T') {
        value.push_str(suffix);
    }
    let parsed = decode_billed_at(&value).ok_or(UsageError::LogDate(key))?;
    Ok(Some(parsed.naive_utc()))
}
