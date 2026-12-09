use axum::Json;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::user_activity::query::QueryIssue;
use serde::Serialize;

use crate::daily_activity_common::scope::resolved_scope;
use crate::daily_activity_entities::EntityScopeContext;
use crate::daily_activity_routes::DailyActivityRouteState;
use crate::daily_activity_routes::decode::{
    CacheLeakageQuery, KeyPageQuery, ModelTopKeysQuery, decode_cache_leakage, decode_key_page,
    decode_model_top_keys,
};
use crate::daily_activity_routes::error::{FailureLine, RouteError};
use crate::daily_activity_routes::mapping::key_activity_rows;
use crate::daily_activity_routes::request::{Prepared, RequestSource, prepare};
use crate::daily_activity_routes::response::{
    CacheLeakageKeysResponse, DailyActivityKeyPageResponse, ModelTopKeysResponse,
};
use crate::daily_activity_routes::wrapper::manage;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

pub(super) async fn key_page(
    State(state): State<DailyActivityRouteState>,
    Extension(resolver): Extension<EntityScopeResolver>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let request = decode_key_page(&resolver, raw_query.as_deref());
    let prepared = match prepare(caller, &state, FailureLine::KeyPage) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    if !request.issues.is_empty() {
        return validation(request.issues);
    }
    let Prepared { auth, source } = prepared;
    let handler = key_page_body(&auth, &source, &resolver, request);
    manage("key_page", FailureLine::KeyPage, &auth, handler).await
}

async fn key_page_body(
    auth: &UserAPIKeyAuth,
    source: &RequestSource,
    resolver: &EntityScopeResolver,
    request: KeyPageQuery,
) -> Result<DailyActivityKeyPageResponse, RouteError> {
    let KeyPageQuery {
        query,
        offset,
        limit,
        ..
    } = request;
    let context = EntityScopeContext {
        auth,
        lookup: source.lookup.as_ref(),
        database: source.database.clone(),
    };
    let repository = source.repository.repository();
    let resolved = resolved_scope(resolver.entity, &context, &query, false).await?;
    let page = repository.key_page(&resolved.scope, offset, limit).await?;
    let api_keys = key_activity_rows(repository, page.rows, &resolved).await?;
    Ok(DailyActivityKeyPageResponse {
        api_keys,
        total_api_keys: page.total_api_keys,
        offset,
        limit,
    })
}

pub(super) async fn model_top_keys(
    State(state): State<DailyActivityRouteState>,
    Extension(resolver): Extension<EntityScopeResolver>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let request = decode_model_top_keys(&resolver, raw_query.as_deref());
    let prepared = match prepare(caller, &state, FailureLine::ModelTopKeys) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    if !request.issues.is_empty() {
        return validation(request.issues);
    }
    let Prepared { auth, source } = prepared;
    let handler = model_top_keys_body(&auth, &source, &resolver, request);
    manage("model_top_keys", FailureLine::ModelTopKeys, &auth, handler).await
}

async fn model_top_keys_body(
    auth: &UserAPIKeyAuth,
    source: &RequestSource,
    resolver: &EntityScopeResolver,
    request: ModelTopKeysQuery,
) -> Result<ModelTopKeysResponse, RouteError> {
    let ModelTopKeysQuery {
        query,
        model_group,
        by_model_group,
        limit,
        ..
    } = request;
    let context = EntityScopeContext {
        auth,
        lookup: source.lookup.as_ref(),
        database: source.database.clone(),
    };
    let repository = source.repository.repository();
    let resolved = resolved_scope(resolver.entity, &context, &query, false).await?;
    let rows = repository
        .model_top_keys(&resolved.scope, &model_group, by_model_group, limit)
        .await?;
    let api_keys = key_activity_rows(repository, rows, &resolved).await?;
    Ok(ModelTopKeysResponse {
        model: model_group,
        by_model_group,
        api_keys,
    })
}

pub(super) async fn cache_leakage_keys(
    State(state): State<DailyActivityRouteState>,
    Extension(resolver): Extension<EntityScopeResolver>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let request = decode_cache_leakage(&resolver, raw_query.as_deref());
    let prepared = match prepare(caller, &state, FailureLine::CacheLeakage) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    if !request.issues.is_empty() {
        return validation(request.issues);
    }
    let Prepared { auth, source } = prepared;
    let handler = cache_leakage_body(&auth, &source, &resolver, request);
    manage(
        "cache_leakage_keys",
        FailureLine::CacheLeakage,
        &auth,
        handler,
    )
    .await
}

async fn cache_leakage_body(
    auth: &UserAPIKeyAuth,
    source: &RequestSource,
    resolver: &EntityScopeResolver,
    request: CacheLeakageQuery,
) -> Result<CacheLeakageKeysResponse, RouteError> {
    let CacheLeakageQuery { query, limit, .. } = request;
    let context = EntityScopeContext {
        auth,
        lookup: source.lookup.as_ref(),
        database: source.database.clone(),
    };
    let repository = source.repository.repository();
    let resolved = resolved_scope(resolver.entity, &context, &query, false).await?;
    let rows = repository
        .cache_leakage_keys(&resolved.scope, limit)
        .await?;
    let api_keys = key_activity_rows(repository, rows, &resolved).await?;
    Ok(CacheLeakageKeysResponse { api_keys })
}

// LiteLLM's RequestValidationError handler sends only type, loc and msg, in the order the parameters were validated
fn validation(issues: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: issues }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<QueryIssue>,
}
