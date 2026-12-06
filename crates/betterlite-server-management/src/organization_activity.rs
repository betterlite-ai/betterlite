use std::collections::BTreeMap;
use std::future::Future;

use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;

use self::error::OrganizationActivityError;
use self::scope::{
    ORGANIZATION_ID_FIELD, OrganizationActivityCaller, OrganizationActivityStore,
    resolve_organization_daily_activity_scope,
};

pub mod error;
pub mod query;
pub mod scope;
pub mod store;
mod tests;

// the query parameters the route decodes, with pydantic's defaults applied
pub struct OrganizationActivityQuery {
    pub organization_ids: Option<String>,
    pub exclude_organization_ids: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

// everything B3091's get_daily_activity receives for the organization table
pub struct OrganizationDailyActivityRequest {
    pub table: DailyActivityTable,
    pub entity_id_field: &'static str,
    pub entity_ids: Option<Vec<String>>,
    pub exclude_entity_ids: Vec<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub page: i64,
    pub page_size: i64,
    pub organization_metadata: BTreeMap<String, Option<String>>,
}

// get_daily_activity's two public failures: the 400 date range and the 500 the except block wraps
#[derive(Debug, thiserror::Error)]
pub enum DailyActivityFailure {
    #[error("{reason}")]
    InvalidDate { reason: String },
    #[error("{message}")]
    Failed { message: String },
}

// the daily activity page B3091 serves, behind a port so this module stays free of its crate
pub trait OrganizationDailyActivityService {
    fn daily_activity(
        &self,
        request: OrganizationDailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send;
}

pub async fn organization_daily_activity<S, A>(
    database: Option<&S>,
    caller: OrganizationActivityCaller<'_>,
    query: OrganizationActivityQuery,
    activity: &A,
) -> Result<DailySpendPage, OrganizationActivityError>
where
    S: OrganizationActivityStore + ?Sized,
    A: OrganizationDailyActivityService + ?Sized,
{
    let Some(store) = database else {
        return Err(OrganizationActivityError::DatabaseNotConnected);
    };
    let organization_ids = split_ids(query.organization_ids.as_deref());
    let exclude_entity_ids =
        split_ids(query.exclude_organization_ids.as_deref()).unwrap_or_default();
    let scope =
        resolve_organization_daily_activity_scope(store, caller, organization_ids.as_deref())
            .await?;
    let request = OrganizationDailyActivityRequest {
        table: DailyActivityTable::Organization,
        entity_id_field: ORGANIZATION_ID_FIELD,
        entity_ids: scope.organization_ids,
        exclude_entity_ids,
        start_date: query.start_date,
        end_date: query.end_date,
        model: query.model,
        api_key: query.api_key,
        page: query.page,
        page_size: query.page_size,
        organization_metadata: scope.organization_metadata,
    };
    activity
        .daily_activity(request)
        .await
        .map_err(OrganizationActivityError::from)
}

// a truthy parameter splits on commas without trimming or deduplication; an empty one is absent
fn split_ids(value: Option<&str>) -> Option<Vec<String>> {
    value
        .filter(|text| !text.is_empty())
        .map(|text| text.split(',').map(str::to_owned).collect())
}
