use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::response::IntoResponse as _;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_key_lookup::jwt::{DatabaseJwtMappings, JwtMappingSource};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;
use betterlite_server_management::organization_update::error::LegacyError;
use betterlite_server_management::organization_update::http;
use betterlite_server_management::organization_update::state::{
    BudgetWrite, KeyCache, LegacyCaller, NestedBudget, OrganizationAccess, OrganizationUpdateState,
};
use betterlite_server_management::organization_update::store::PostgresOrganizationTables;
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
// ast-grep-ignore: no-long-names
use crate::organization_create::budget::handle_nested_budget_structure_in_organization_update_request as flatten_budget;
use crate::organization_create::caller::OrgCaller;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let stores = routed_stores(state);
    let store = stores.as_ref().map(|routed| Arc::clone(&routed.writer));
    let jwt: Option<Arc<dyn JwtMappingSource>> = stores.map(|routed| {
        let mappings: Arc<dyn JwtMappingSource> = Arc::new(DatabaseJwtMappings {
            stores: routed,
            default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
            tracker: Arc::new(DbLookupStallTracker {
                clock: DatabaseClock,
                last_hit: Mutex::new(None),
            }),
            tasks: TaskTracker::new(),
        });
        mappings
    });
    let budget_store: Option<Arc<dyn BudgetStore>> = store.as_ref().map(|writer| {
        let budget: Arc<dyn BudgetStore> = Arc::new(PostgresBudgetStore::new(Arc::clone(writer)));
        budget
    });
    http::mount(Arc::new(OrganizationUpdateState {
        database: store,
        access: Arc::new(LegacyAccess),
        nested_budget: Arc::new(NestedBudgetAdapter),
        budget: Arc::new(BudgetAdapter {
            store: budget_store,
            reset: state.config.sections.budget_reset.clone(),
            database: TimeZoneDatabase::from_env(),
        }),
        tables: Arc::new(PostgresOrganizationTables),
        jwt,
        key_cache: Arc::new(AuthKeyCache),
    }))
}

// B826's key-derived caller and _verify_org_access, behind this handler's own ports
struct LegacyAccess;

#[async_trait]
impl OrganizationAccess for LegacyAccess {
    #[cfg_attr(test, mutants::skip)]
    fn caller(&self, principal: &Principal) -> Result<LegacyCaller, LegacyError> {
        let identity =
            caller_identity(principal).map_err(|error| LegacyError::Internal(Box::new(error)))?;
        Ok(LegacyCaller {
            user_id: identity.user_id,
            user_role: identity.user_role,
            admin_view: caller_has_admin_view(principal),
        })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn verify(
        &self,
        organization_id: &str,
        caller: &LegacyCaller,
        store: &PostgresStore,
    ) -> Result<(), LegacyError> {
        let org_caller = OrgCaller {
            user_id: caller.user_id.clone(),
            user_role: None,
            models: Vec::new(),
            admin_view: caller.admin_view,
        };
        verify_org_access(organization_id, &org_caller, &DatabaseUserLookup { store })
            .await
            .map_err(|error| match error {
                OrgAccessError::Denied => LegacyError::AccessDenied,
                OrgAccessError::DatabaseNotConnected => LegacyError::DatabaseNotConnected,
                other @ (OrgAccessError::Session(_)
                | OrgAccessError::MembershipRead(_)
                | OrgAccessError::Record(_)) => LegacyError::Internal(Box::new(other)),
            })
    }
}

struct NestedBudgetAdapter;

impl NestedBudget for NestedBudgetAdapter {
    #[cfg_attr(test, mutants::skip)]
    fn flatten(
        &self,
        raw: BTreeMap<String, JsonData>,
    ) -> Result<BTreeMap<String, JsonData>, LegacyError> {
        flatten_budget(raw).map_err(|error| LegacyError::Internal(Box::new(error)))
    }
}

// B829's update_budget; its own refusal body and status reach the caller unchanged
struct BudgetAdapter {
    store: Option<Arc<dyn BudgetStore>>,
    reset: BudgetResetSettings,
    database: TimeZoneDatabase,
}

#[async_trait]
impl BudgetWrite for BudgetAdapter {
    #[cfg_attr(test, mutants::skip)]
    async fn update(
        &self,
        principal: &Principal,
        request: BTreeMap<String, JsonData>,
    ) -> Result<(), LegacyError> {
        let caller = Caller::from_principal(principal)
            .map_err(|error| LegacyError::Internal(Box::new(error)))?;
        let document = serde_json::to_value(JsonData::Object(request))
            .map_err(|error| LegacyError::Internal(Box::new(error)))?;
        let write_request = BudgetNewRequest::from_value(&document)
            .map_err(|error| LegacyError::Internal(Box::new(error)))?;
        let clock = BudgetResetClock {
            now: Utc::now(),
            settings: &self.reset,
            database: &self.database,
        };
        let context = BudgetContext {
            store: self.store.as_deref(),
            caller: &caller,
        };
        context
            .write(ValuesMode::Update, write_request, &clock)
            .await
            .map(|_row| ())
            .map_err(|error| LegacyError::Budget(Box::new(error.into_response())))
    }
}

// no shared auth cache yet (B8610, B734); docs/deviations/B827.yaml records the no-op
struct AuthKeyCache;

#[async_trait]
impl KeyCache for AuthKeyCache {
    #[cfg_attr(test, mutants::skip)]
    async fn delete_key_objects(&self, _hashed_tokens: &[String]) {}

    #[cfg_attr(test, mutants::skip)]
    async fn evict_mapping_keys(&self, _cache_keys: &[String]) {}
}

mod tests;
