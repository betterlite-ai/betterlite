use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Extension;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::member_row_write::Settings as MemberSettings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_models::decisions::Json as JsonValue;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::error_body::{AuthenticationFailure, authentication_error};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::organization_members::error::MemberError;
use betterlite_server_management::organization_members::response::{internal_error, unprocessable};
use betterlite_server_management::organization_members::service::{
    BudgetWriteMode, MemberAccess, MemberAccessError, MemberBudgetWrite, MemberCaller,
};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
use crate::organization_create::caller::OrgCaller;
use crate::state::creation_defaults::CreationDefaults;

pub(crate) struct Engine {
    pub(crate) stores: Option<RoutedStores>,
    pub(crate) budget: Option<Arc<dyn BudgetStore>>,
    pub(crate) member_settings: MemberSettings,
    pub(crate) creation_defaults: Arc<CreationDefaults>,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}

pub(crate) struct Prepared {
    pub(crate) principal: Principal,
    pub(crate) caller: MemberCaller,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn prepare(caller: Option<Extension<AuthContext>>) -> Result<Prepared, Box<Response>> {
    let Some(Extension(context)) = caller else {
        return Err(Box::new(authentication_error(
            &AuthenticationFailure::Missing,
        )));
    };
    let principal = context.principal;
    let identity = caller_identity(&principal).map_err(|error| {
        tracing::error!(error = %error, "the organization member caller cannot be read");
        internal_error()
    })?;
    let member = MemberCaller {
        user_id: identity.user_id,
        user_role: identity.user_role,
        admin_view: caller_has_admin_view(&principal),
    };
    Ok(Prepared {
        principal,
        caller: member,
    })
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn decode<T>(
    body: &[u8],
    parse: fn(&JsonValue) -> Result<T, MemberContractError>,
) -> Result<T, Box<Response>> {
    let value = serde_json::from_slice::<JsonValue>(body)
        .map_err(|error| Box::new(unprocessable(&MemberContractError::from(error))))?;
    parse(&value).map_err(|error| Box::new(unprocessable(&error)))
}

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

pub(crate) struct RouteBudget<'engine> {
    pub(crate) store: Option<&'engine dyn BudgetStore>,
    pub(crate) caller: Caller,
    pub(crate) reset: &'engine BudgetResetSettings,
    pub(crate) database: &'engine TimeZoneDatabase,
}

fn budget_request(budget_id: &str, max_budget: Decimal) -> BudgetNewRequest {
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
        supplied: BTreeSet::from([String::from("budget_id"), String::from("max_budget")]),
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
        MemberError::AccessDenied | MemberError::GlobalAdminProtected => ("HTTPException", 403),
        // the endpoint raises this one itself, so it keeps HTTPException's own class
        MemberError::DatabaseNotConnected => ("HTTPException", 500),
        MemberError::OrganizationNotFound(_)
        | MemberError::MultipleEmailUsers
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

mod tests;
