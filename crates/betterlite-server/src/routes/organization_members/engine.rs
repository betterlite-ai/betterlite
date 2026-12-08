use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use axum::response::IntoResponse as _;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::organization_members::error::MemberError;
use betterlite_server_management::organization_members::service::{
    BudgetWriteMode, MemberAccess, MemberAccessError, MemberBudgetWrite, MemberCaller,
    MemberDefaults,
};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::error_handlers::request::failure_facts;
use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
use crate::organization_create::caller::OrgCaller;

pub(crate) struct Engine {
    pub(crate) store: Option<Arc<PostgresStore>>,
    pub(crate) budget: Option<Arc<dyn BudgetStore>>,
    pub(crate) defaults: MemberDefaults,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}

// B826's _verify_org_access over the store the handler already checked
pub(crate) struct RouteAccess<'engine> {
    pub(crate) store: Option<&'engine PostgresStore>,
}

#[async_trait]
impl MemberAccess for RouteAccess<'_> {
    async fn verify(
        &self,
        organization_id: &str,
        caller: &MemberCaller,
    ) -> Result<(), MemberAccessError> {
        let Some(store) = self.store else {
            return Err(MemberAccessError::DatabaseNotConnected);
        };
        let org_caller = OrgCaller {
            user_id: caller.user_id.clone(),
            user_role: None,
            models: Vec::new(),
            admin_view: caller.admin_view,
        };
        verify_org_access(organization_id, &org_caller, &DatabaseUserLookup { store })
            .await
            .map_err(|error| match error {
                OrgAccessError::Denied => MemberAccessError::Denied,
                OrgAccessError::DatabaseNotConnected => MemberAccessError::DatabaseNotConnected,
                OrgAccessError::Session(_)
                | OrgAccessError::MembershipRead(_)
                | OrgAccessError::Record(_) => MemberAccessError::Unavailable,
            })
    }
}

// B829's new_budget/update_budget with this request's caller as the actor
pub(crate) struct RouteBudget<'engine> {
    pub(crate) store: Option<&'engine dyn BudgetStore>,
    pub(crate) caller: Caller,
    pub(crate) reset: &'engine BudgetResetSettings,
    pub(crate) database: &'engine TimeZoneDatabase,
}

fn budget_request(budget_id: &str, max_budget: Decimal) -> BudgetNewRequest {
    let mut supplied = BTreeSet::new();
    supplied.insert(String::from("budget_id"));
    supplied.insert(String::from("max_budget"));
    BudgetNewRequest {
        budget_id: Some(budget_id.to_owned()),
        max_budget: Some(Amount(max_budget)),
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration: None,
        model_max_budget: None,
        budget_reset_at: None,
        supplied,
    }
}

#[async_trait]
impl MemberBudgetWrite for RouteBudget<'_> {
    async fn write(
        &self,
        mode: BudgetWriteMode,
        budget_id: &str,
        max_budget: Decimal,
    ) -> Result<(), MemberError> {
        let values_mode = match mode {
            BudgetWriteMode::Create => ValuesMode::Create,
            BudgetWriteMode::Update => ValuesMode::Update,
        };
        let request = budget_request(budget_id, max_budget);
        let clock = BudgetResetClock {
            now: Utc::now(),
            settings: self.reset,
            database: self.database,
        };
        let context = BudgetContext {
            store: self.store,
            caller: &self.caller,
        };
        context
            .write(values_mode, request, &clock)
            .await
            .map(|_row| ())
            .map_err(|error| MemberError::Budget(Box::new(error.into_response())))
    }
}

// what the management wrapper's span and alert see; both effects are no-ops for these endpoints
pub(crate) fn facts(error: &MemberError) -> ExceptionFacts {
    let (class_name, status) = match error {
        MemberError::AccessDenied => ("HTTPException", 403),
        MemberError::OrganizationNotFound(_) => ("HTTPException", 400),
        MemberError::DatabaseNotConnected => ("HTTPException", 500),
        MemberError::GlobalAdminProtected => ("HTTPException", 403),
        MemberError::MultipleEmailUsers
        | MemberError::EmailLookup { .. }
        | MemberError::EmailUserMissing(_)
        | MemberError::MembershipLookup { .. }
        | MemberError::MemberMissing(_)
        | MemberError::FinalMemberMissing { .. }
        | MemberError::Budget(_) => ("HTTPException", 400),
        MemberError::AccessUnavailable
        | MemberError::UserObjectMissing { .. }
        | MemberError::UserMissing { .. }
        | MemberError::Defaults(_)
        | MemberError::Storage(_) => ("InternalServerError", 500),
    };
    failure_facts(class_name, error.to_string(), Some(status))
}
