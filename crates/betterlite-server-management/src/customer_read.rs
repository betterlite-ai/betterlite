use std::collections::BTreeMap;
use std::future::Future;

use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;

use self::error::CustomerActivityError;
use self::scope::{
    CUSTOMER_ID_FIELD, CustomerAliasStore, comma_ids, require_customer_activity_admin,
    resolve_customer_daily_activity_scope,
};
use crate::organization_activity::DailyActivityFailure;

pub mod error;
pub mod query;
pub mod scope;
pub mod service;
pub mod store;
mod tests;

// The three GET reads the customer management router serves twice: the documented /customer
// path and LiteLLM's include_in_schema=False /end_user alias.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomerReadEndpoint {
    Info,
    List,
    DailyActivity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomerReadRoute {
    pub path: &'static str,
    pub endpoint: CustomerReadEndpoint,
    pub documented: bool,
}

pub const CUSTOMER_READ_ROUTES: [CustomerReadRoute; 6] = [
    CustomerReadRoute {
        path: "/customer/info",
        endpoint: CustomerReadEndpoint::Info,
        documented: true,
    },
    CustomerReadRoute {
        path: "/end_user/info",
        endpoint: CustomerReadEndpoint::Info,
        documented: false,
    },
    CustomerReadRoute {
        path: "/customer/list",
        endpoint: CustomerReadEndpoint::List,
        documented: true,
    },
    CustomerReadRoute {
        path: "/end_user/list",
        endpoint: CustomerReadEndpoint::List,
        documented: false,
    },
    CustomerReadRoute {
        path: "/customer/daily/activity",
        endpoint: CustomerReadEndpoint::DailyActivity,
        documented: true,
    },
    CustomerReadRoute {
        path: "/end_user/daily/activity",
        endpoint: CustomerReadEndpoint::DailyActivity,
        documented: false,
    },
];

const DEFAULT_PAGE: i64 = 1;
const DEFAULT_PAGE_SIZE: i64 = 10;

// The activity query after FastAPI's defaults; the route fills it from the request's last values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomerDailyActivityQuery {
    pub end_user_ids: Option<String>,
    pub exclude_end_user_ids: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

impl Default for CustomerDailyActivityQuery {
    fn default() -> Self {
        Self {
            end_user_ids: None,
            exclude_end_user_ids: None,
            start_date: None,
            end_date: None,
            model: None,
            api_key: None,
            page: DEFAULT_PAGE,
            page_size: DEFAULT_PAGE_SIZE,
        }
    }
}

// The filters get_daily_activity receives unchanged from the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomerActivityFilters {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

// Everything B3091's get_daily_activity receives for the end-user table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomerDailyActivityRequest {
    pub table: DailyActivityTable,
    pub entity_id_field: &'static str,
    pub entity_ids: Option<Vec<String>>,
    pub entity_metadata: BTreeMap<String, Option<String>>,
    pub exclude_entity_ids: Vec<String>,
    pub filters: CustomerActivityFilters,
}

// The daily activity page B3091 serves, behind a port so this module stays free of its crate.
pub trait CustomerDailyActivityService {
    fn customer_page(
        &self,
        request: CustomerDailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send;
}

// Admin-only, no customer-self branch: the 401 comes before the database 500.
pub async fn customer_daily_activity<S, A>(
    database: Option<&S>,
    role: Option<&str>,
    query: CustomerDailyActivityQuery,
    activity: &A,
) -> Result<DailySpendPage, CustomerActivityError>
where
    S: CustomerAliasStore + ?Sized + Sync,
    A: CustomerDailyActivityService + ?Sized + Sync,
{
    require_customer_activity_admin(role)?;
    let Some(store) = database else {
        return Err(CustomerActivityError::DatabaseNotConnected);
    };
    let end_user_ids = comma_ids(query.end_user_ids.as_deref());
    let exclude_end_user_ids = comma_ids(query.exclude_end_user_ids.as_deref()).unwrap_or_default();
    let scope = resolve_customer_daily_activity_scope(store, end_user_ids.as_deref()).await?;
    let request = CustomerDailyActivityRequest {
        table: DailyActivityTable::Customer,
        entity_id_field: CUSTOMER_ID_FIELD,
        entity_ids: scope.end_user_ids,
        entity_metadata: scope.end_user_metadata,
        exclude_entity_ids: exclude_end_user_ids,
        filters: CustomerActivityFilters {
            start_date: query.start_date,
            end_date: query.end_date,
            model: query.model,
            api_key: query.api_key,
            page: query.page,
            page_size: query.page_size,
        },
    };
    activity
        .customer_page(request)
        .await
        .map_err(CustomerActivityError::from)
}
