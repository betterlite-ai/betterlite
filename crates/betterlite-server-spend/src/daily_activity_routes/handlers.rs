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
use crate::daily_activity_routes::ReportRoute;
use crate::daily_activity_routes::decode::{ReportParams, decode_report};
use crate::daily_activity_routes::error::RouteError;
use crate::daily_activity_routes::mapping::key_activity_rows;
use crate::daily_activity_routes::request::{Prepared, RequestSource, prepare};
use crate::daily_activity_routes::response::{
    CacheLeakageKeysResponse, DailyActivityKeyPageResponse, KeyReportResponse, ModelTopKeysResponse,
};
use crate::daily_activity_routes::wrapper::manage;
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

// One handler serves all three reports: the ReportRoute extension names the resolver, the report and the management operation, and everything after the parameter step is shared
pub(super) async fn key_report(
    State(state): State<DailyActivityRouteState>,
    Extension(route): Extension<ReportRoute>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let request = decode_report(route.kind, route.resolver, raw_query.as_deref());
    let failure = route.kind.failure_line();
    let prepared = match prepare(caller, &state, failure) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    if !request.issues.is_empty() {
        return validation(request.issues);
    }
    let Prepared { auth, source } = prepared;
    let handler = report_body(
        &auth,
        &source,
        route.resolver,
        &request.query,
        request.params,
    );
    manage(route.operation, failure, &auth, handler).await
}

async fn report_body(
    auth: &UserAPIKeyAuth,
    source: &RequestSource,
    entity_resolver: &EntityScopeResolver,
    query: &EntityQuery,
    params: ReportParams,
) -> Result<KeyReportResponse, RouteError> {
    let context = scoped(auth, source);
    let repository = source.repository.repository();
    let resolved = resolved_scope(entity_resolver.entity, &context, query, false).await?;
    Ok(match params {
        ReportParams::KeyPage { offset, limit } => {
            let page = repository.key_page(&resolved.scope, offset, limit).await?;
            KeyReportResponse::KeyPage(DailyActivityKeyPageResponse {
                api_keys: key_activity_rows(repository, page.rows, &resolved).await?,
                total_api_keys: page.total_api_keys,
                offset,
                limit,
            })
        }
        ReportParams::ModelTopKeys {
            model_group,
            by_model_group,
            limit,
        } => {
            let rows = repository
                .model_top_keys(&resolved.scope, &model_group, by_model_group, limit)
                .await?;
            KeyReportResponse::ModelTopKeys(ModelTopKeysResponse {
                model: model_group,
                by_model_group,
                api_keys: key_activity_rows(repository, rows, &resolved).await?,
            })
        }
        ReportParams::CacheLeakage { limit } => {
            let rows = repository
                .cache_leakage_keys(&resolved.scope, limit)
                .await?;
            KeyReportResponse::CacheLeakage(CacheLeakageKeysResponse {
                api_keys: key_activity_rows(repository, rows, &resolved).await?,
            })
        }
    })
}

// The caller, lookup and store every report resolves its entity scope through
fn scoped<'caller>(
    auth: &'caller UserAPIKeyAuth,
    source: &'caller RequestSource,
) -> EntityScopeContext<'caller> {
    EntityScopeContext {
        auth,
        lookup: source.lookup.as_ref(),
        database: source.database.clone(),
    }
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
