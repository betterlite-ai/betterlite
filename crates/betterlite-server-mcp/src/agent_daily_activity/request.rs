use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_base::model_query::read_query;
use betterlite_server_management::key_list::query::QueryIssue;
use betterlite_server_management::key_list::query::values::{IntegerBounds, integer_param};

use super::error::AgentActivityError;
use super::ports::{AgentGrants, AgentRows, AgentsFeatureGate};
use super::scope::{AgentActivityResolver, AgentMetadata};
use crate::agent_endpoints::agent_listing::query::validation_response;

mod tests;

pub const PATH: &str = "/agent/daily/activity";

#[derive(Debug, PartialEq, Eq)]
pub struct AgentActivityQuery {
    pub agent_ids: Option<Vec<String>>,
    pub exclude_agent_ids: Option<Vec<String>>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key_hash: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

fn split_ids(value: Option<&str>) -> Option<Vec<String>> {
    value
        .filter(|text| !text.is_empty())
        .map(|text| text.split(',').map(str::to_owned).collect())
}

pub fn parse_agent_query(raw: Option<&str>) -> Result<AgentActivityQuery, Vec<QueryIssue>> {
    let (mut values, _) = read_query::<0>(raw, []).unwrap_or_default();
    let mut issues = Vec::new();
    let mut integer = |name, default| {
        let bounds = IntegerBounds {
            name,
            default,
            minimum: i64::MIN,
            maximum: i64::MAX,
        };
        integer_param(values.get(name).map(String::as_str), bounds, &mut issues)
    };
    let page = integer("page", 1);
    let page_size = integer("page_size", 10);
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(AgentActivityQuery {
        agent_ids: split_ids(values.get("agent_ids").map(String::as_str)),
        exclude_agent_ids: split_ids(values.get("exclude_agent_ids").map(String::as_str)),
        start_date: values.remove("start_date"),
        end_date: values.remove("end_date"),
        model: values.remove("model"),
        api_key_hash: values.remove("api_key"),
        page,
        page_size,
    })
}

// The spend crate supplies B3091 and consumes the resolver for its other five reports.
pub trait AgentPages: Send + Sync + 'static {
    fn page(
        &self,
        table: DailyActivityTable,
        query: AgentActivityQuery,
        metadata: BTreeMap<String, AgentMetadata>,
    ) -> impl Future<Output = Result<DailySpendPage, Box<Response>>> + Send;
}

pub fn router<Grants, Rows, Features, Pages>(pages: Option<Arc<Pages>>) -> Router
where
    Grants: AgentGrants + Send + 'static,
    Rows: AgentRows + Send + 'static,
    Features: AgentsFeatureGate + Send + 'static,
    Pages: AgentPages,
{
    let invalid_method = || async {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            [(ALLOW, "GET")],
            Json(DetailBody {
                detail: "Method Not Allowed",
            }),
        )
    };
    let methods = get(handle::<Grants, Rows, Features, Pages>)
        .head(invalid_method)
        .fallback(invalid_method);
    Router::new().route(PATH, methods).with_state(pages)
}

async fn handle<Grants, Rows, Features, Pages>(
    State(pages): State<Option<Arc<Pages>>>,
    Extension(resolver): Extension<Arc<AgentActivityResolver<Grants, Rows, Features>>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Response
where
    Grants: AgentGrants + Send + 'static,
    Rows: AgentRows + Send + 'static,
    Features: AgentsFeatureGate + Send + 'static,
    Pages: AgentPages,
{
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let Some(auth) = context.principal.source_key.0.as_ref() else {
        return unauthenticated();
    };
    let query = match parse_agent_query(raw.as_deref()) {
        Ok(query) => query,
        Err(issues) => return validation_response(issues),
    };
    get_agent_daily_activity(&resolver, pages.as_deref(), query, auth).await
}

async fn get_agent_daily_activity<Grants, Rows, Features, Pages>(
    resolver: &AgentActivityResolver<Grants, Rows, Features>,
    pages: Option<&Pages>,
    mut query: AgentActivityQuery,
    auth: &UserAPIKeyAuth,
) -> Response
where
    Grants: AgentGrants,
    Rows: AgentRows,
    Features: AgentsFeatureGate,
    Pages: AgentPages,
{
    if let Err(denial) = resolver.features.check_agents(auth).await {
        return AgentActivityError::from(denial).into_response();
    }
    let Some(source) = pages else {
        let error = CommonProxyErrors::DbNotConnectedError.as_str();
        let detail = BTreeMap::from([("error", error)]);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody { detail }),
        )
            .into_response();
    };
    let scope = match resolver.resolve_scope(query.agent_ids, auth).await {
        Ok(scope) => scope,
        Err(error) => return error.into_response(),
    };
    if matches!(scope.agent_ids.as_deref(), Some([])) {
        let mut empty = DailySpendPage {
            results: Vec::new(),
            metadata: DailySpendMetadata::default(),
        };
        empty.metadata.page = query.page;
        empty.metadata.total_pages = 0;
        return Json(empty).into_response();
    }
    query.agent_ids = scope.agent_ids;
    match source
        .page(DailyActivityTable::Agent, query, scope.agent_metadata)
        .await
    {
        Ok(page) => Json(page).into_response(),
        Err(response) => *response,
    }
}
