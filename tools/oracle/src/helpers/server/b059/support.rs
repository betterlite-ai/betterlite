use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_db::identity_rows::PydanticBool;
use betterlite_server_management::customer_create::rows::CustomerResponse;
use betterlite_server_management::customer_read::error::StoreError;
use betterlite_server_management::customer_read::scope::{CustomerAliasStore, EndUserAliasRow};
use betterlite_server_management::customer_read::store::CustomerReadStore;
use betterlite_server_management::customer_read::{
    CustomerDailyActivityRequest, CustomerDailyActivityService,
};
use betterlite_server_management::organization_activity::DailyActivityFailure;
use rust_decimal::Decimal;

use super::Input;

// The fake Prisma table: rows answer find_first, find_many and find_many_in in LiteLLM's order.
pub(super) struct Script {
    rows: Vec<CustomerResponse>,
    aliases: Vec<EndUserAliasRow>,
    events: Mutex<Vec<String>>,
}

impl Script {
    pub(super) fn new(input: &Input) -> Self {
        let mut rows = Vec::with_capacity(input.rows.len());
        let mut aliases = Vec::with_capacity(input.rows.len());
        for row in &input.rows {
            rows.push(CustomerResponse {
                user_id: row.user_id.clone(),
                blocked: PydanticBool(row.blocked),
                alias: row.alias.clone(),
                spend: Decimal::ZERO,
                allowed_model_region: None,
                default_model: None,
                budget_id: None,
                litellm_budget_table: None,
                object_permission_id: None,
                object_permission: None,
            });
            aliases.push(EndUserAliasRow {
                user_id: row.user_id.clone(),
                alias: row.alias.clone(),
            });
        }
        Self {
            rows,
            aliases,
            events: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn clear_events(&self) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CustomerReadStore for Script {
    fn find_customer(
        &self,
        end_user_id: &str,
    ) -> impl Future<Output = Result<Option<CustomerResponse>, StoreError>> + Send {
        ready(Ok(self
            .rows
            .iter()
            .find(|row| row.user_id == end_user_id)
            .cloned()))
    }

    fn list_customers(
        &self,
    ) -> impl Future<Output = Result<Vec<CustomerResponse>, StoreError>> + Send {
        ready(Ok(self.rows.clone()))
    }
}

impl CustomerAliasStore for Script {
    fn end_user_aliases(
        &self,
        end_user_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<EndUserAliasRow>, StoreError>> + Send {
        let Some(ids) = end_user_ids else {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("find_many all".to_owned());
            return ready(Ok(self.aliases.clone()));
        };
        let mut unique: Vec<&str> = Vec::new();
        for end_user_id in ids {
            if !unique.contains(&end_user_id.as_str()) {
                unique.push(end_user_id);
            }
        }
        if unique.is_empty() {
            return ready(Ok(Vec::new()));
        }
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("find_many_in {}", unique.join(",")));
        ready(Ok(self
            .aliases
            .iter()
            .filter(|row| unique.contains(&row.user_id.as_str()))
            .cloned()
            .collect()))
    }
}

// The get_daily_activity the endpoint calls, replaced so the case sees its arguments.
pub(super) struct Recorder {
    calls: Mutex<Vec<CustomerDailyActivityRequest>>,
}

impl Recorder {
    pub(super) const fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn latest(&self) -> Option<CustomerDailyActivityRequest> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
    }
}

impl CustomerDailyActivityService for Recorder {
    fn customer_page(
        &self,
        request: CustomerDailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        ready(Ok(DailySpendPage {
            results: Vec::new(),
            metadata: DailySpendMetadata::default(),
        }))
    }
}
