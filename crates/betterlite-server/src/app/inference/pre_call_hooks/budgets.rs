use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::key_budget::Denial;
use betterlite_auth::auth_key_budgets::spend::SpendReader;
use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::auth_pricing::routes::request_skips_budget_checks;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_auth::auth_tag_budgets::rows::BudgetRows;
use betterlite_auth::auth_tenant_budgets::alerts::TenantAlertSink;
use betterlite_auth::auth_tenant_budgets::error::TenantBudgetError;
use betterlite_auth::auth_tenant_budgets::tags::max_budget_check;
use betterlite_auth::auth_tenant_budgets::{TenantAdmission, TenantSources};
use betterlite_auth::current_spend::{BUDGET_UNVERIFIABLE_DETAIL, CurrentSpendError};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::adapters::raised_exception;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::key::PreCallKey;
use crate::pre_call::ports::TagBudgets;
use crate::pre_call::rewrites::RequestModel;

const UNVERIFIABLE_STATUS: u16 = 503;

// the router catalog, user_api_key_cache, the tag rows, the spend reader and the alerting proxy_logging_obj
pub(super) struct TagReads {
    pub(super) catalog: Arc<dyn PricingCatalog>,
    pub(super) cache: Arc<dyn TagBudgetCache>,
    pub(super) tags: Arc<dyn BudgetRows<TagTable>>,
    pub(super) reader: Arc<dyn SpendReader>,
    pub(super) alerts: Arc<dyn TenantAlertSink>,
}

// request_skips_budget_checks and tag_max_budget_check_for_tags; database is whether prisma_client exists
pub(super) struct TagBudgetChecks {
    pub(super) database: bool,
    // None when the shared auth collaborators could not be built, which refuses every request at auth already
    pub(super) reads: Option<TagReads>,
}

#[async_trait]
impl<K: PreCallKey> TagBudgets<K> for TagBudgetChecks {
    async fn skips_budget(&self, route: &str, model: &RequestModel) -> bool {
        let requested = match model {
            RequestModel::One(name) => RequestedModels::One(name.clone()),
            RequestModel::Many(names) => RequestedModels::Many(names.clone()),
            RequestModel::Absent => RequestedModels::None,
        };
        let catalog = self.reads.as_ref().map(|reads| reads.catalog.as_ref());
        request_skips_budget_checks(route, &requested, catalog)
    }

    async fn check_tags(&self, tags: &[String], _key: &K) -> Result<(), PreCallFailure> {
        let Some(reads) = &self.reads else {
            return Err(PreCallFailure::Proxy(Box::new(raised_exception(
                String::from("the tag budget checks have no auth collaborators"),
            ))));
        };
        let sources = TenantSources {
            database: self.database,
            organizations: None,
            cache: Some(reads.cache.as_ref()),
            tags: Some(reads.tags.as_ref()),
            groups: None,
        };
        let admission = TenantAdmission {
            reader: reads.reader.as_ref(),
            alerts: Some(reads.alerts.as_ref()),
        };
        max_budget_check(tags, &sources, &admission)
            .await
            .map_err(|error| budget_failure(&error))
    }
}

// only BudgetExceededError becomes the budget_exceeded ProxyException; the 503 and other raises go out as they are
pub(super) fn budget_failure(error: &TenantBudgetError) -> PreCallFailure {
    match error {
        TenantBudgetError::Denied(denial) => {
            PreCallFailure::Proxy(Box::new(budget_exceeded(denial)))
        }
        TenantBudgetError::Spend(CurrentSpendError::Unverifiable { .. }) => {
            let detail = JsonMap::from_iter([(
                String::from("error"),
                JsonValue::String(BUDGET_UNVERIFIABLE_DETAIL.to_owned()),
            )]);
            PreCallFailure::Http {
                status: UNVERIFIABLE_STATUS,
                detail: JsonValue::Object(detail),
            }
        }
        TenantBudgetError::Spend(
            CurrentSpendError::Cache(_)
            | CurrentSpendError::Value(_)
            | CurrentSpendError::Batch(_)
            | CurrentSpendError::Reseed(_),
        )
        | TenantBudgetError::Tag(_) => {
            PreCallFailure::Proxy(Box::new(raised_exception(error.to_string())))
        }
    }
}

fn budget_exceeded(denial: &Denial) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: denial.message.clone(),
        error_type: ProxyErrorTypes::BudgetExceeded.to_string(),
        param: None,
        code: ExceptionCode::Status(i64::from(denial.status_code)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
