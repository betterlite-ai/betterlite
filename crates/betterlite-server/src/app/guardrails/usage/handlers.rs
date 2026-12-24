use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{MatchedPath, Path, Query, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use betterlite_server_guardrails::guardrails::usage_projections::{
    response::EMPTY_OVERVIEW,
    window::{UsageWindow, resolve_usage_window},
};
use betterlite_server_ops::tool_reports::logs::log_pagination;
use chrono::NaiveDateTime;
use http::{Uri, request::Parts};

use super::errors::UsageError;
use super::models::{UsageDetailResponse, UsageLogsResponse};
use super::pages::{self, Filter};
use super::repository::periods;
use super::{Dashboard, Database, POLICIES, Scope};

type Params = BTreeMap<String, String>;

fn usage_window(state: &Dashboard, params: &Params) -> Result<UsageWindow, UsageError> {
    Ok(resolve_usage_window(
        params.get("start_date").map(String::as_str),
        params.get("end_date").map(String::as_str),
        (state.now)(),
    )?)
}

pub(super) async fn overview(
    State(state): State<Arc<Dashboard>>,
    path: MatchedPath,
    Query(params): Query<Params>,
    parts: Parts,
) -> Response {
    let Some(db) = state.database.as_ref() else {
        return Json(&EMPTY_OVERVIEW).into_response();
    };
    let window = match usage_window(&state, &params) {
        Ok(window) => window,
        Err(error) => return error.response(&state, &parts),
    };
    let scope = if path.as_str() == POLICIES {
        Scope::Policies
    } else {
        Scope::Guardrails
    };
    let catalog = match state.catalog(db, scope).await {
        Ok(catalog) => catalog,
        Err(error) => return error.proxy(&state),
    };
    match periods(db, scope, &window, &[]).await {
        Ok(data) => Json(data.overview(&catalog)).into_response(),
        Err(error) => error.proxy(&state),
    }
}

pub(super) async fn detail(
    State(state): State<Arc<Dashboard>>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    parts: Parts,
) -> Response {
    match read_detail(&state, &id, &params).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.response(&state, &parts),
    }
}

async fn read_detail(
    state: &Dashboard,
    id: &str,
    params: &Params,
) -> Result<UsageDetailResponse, UsageError> {
    let db = state.database.as_ref().ok_or(UsageError::Unavailable)?;
    let window = usage_window(state, params)?;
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
) -> Response {
    let page = match log_pagination(uri.query().unwrap_or_default().as_bytes()) {
        Ok(page) => page,
        Err(error) => return error.into_response(),
    };
    let mut output = UsageLogsResponse {
        logs: Vec::new(),
        total: 0,
        page: page.page,
        page_size: page.page_size,
    };
    let Some(db) = state.database.as_ref() else {
        return Json(output).into_response();
    };
    if params.contains_key("guardrail_id") || params.contains_key("policy_id") {
        let filter = match log_filter(&state, db, &params).await {
            Ok(filter) => filter,
            Err(error) => return error.proxy(&state),
        };
        let action = params.get("action").map(String::as_str);
        if let Err(error) = pages::logs(db, &filter, action, &mut output).await {
            return error.proxy(&state);
        }
    }
    Json(output).into_response()
}

async fn log_filter<'query>(
    state: &Dashboard,
    db: &Database,
    params: &'query Params,
) -> Result<Filter<'query>, UsageError> {
    let mut ids = Vec::new();
    if let Some(key) = params.get("guardrail_id") {
        ids.push(key.clone());
        let record = state.lookup(db, key).await?;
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
