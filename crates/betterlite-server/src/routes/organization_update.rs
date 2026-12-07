use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Router;
use axum::response::IntoResponse as _;
use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::transport::{InvalidationTransport as _, PubSubTransport};
use betterlite_auth::auth_key_lookup::jwt::{DatabaseJwtMappings, JwtMappingSource};
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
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

use crate::app::spend::cli_writer_store;
use crate::organization_create::access::{DatabaseUserLookup, OrgAccessError, verify_org_access};
// ast-grep-ignore: no-long-names
use crate::organization_create::budget::handle_nested_budget_structure_in_organization_update_request as flatten_budget;
use crate::organization_create::caller::OrgCaller;
use crate::state::ServerState;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

type CacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let jwt: Option<Arc<dyn JwtMappingSource>> = store.as_ref().map(|writer| {
        let mappings: Arc<dyn JwtMappingSource> = Arc::new(DatabaseJwtMappings {
            reader: writer.as_ref().clone(),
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
        key_cache: Arc::new(AuthKeyCache {
            invalidation: local_invalidation(state),
        }),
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

// B734's delete_cache_key_objects and B878's evict_and_broadcast over the cache this server builds
struct AuthKeyCache {
    invalidation: Option<AuthInvalidation>,
}

#[async_trait]
impl KeyCache for AuthKeyCache {
    #[cfg_attr(test, mutants::skip)]
    async fn delete_key_objects(&self, hashed_tokens: &[String]) {
        if let Some(invalidation) = &self.invalidation {
            invalidation.delete_cache_key_objects(hashed_tokens).await;
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn evict_mapping_keys(&self, cache_keys: &[String]) {
        if let Some(invalidation) = &self.invalidation {
            invalidation
                .transport
                .evict_and_broadcast(cache_keys, invalidation)
                .await;
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn cache_clock() -> CacheClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

#[cfg_attr(test, mutants::skip)]
fn dual_settings(state: &Arc<ServerState>) -> DualCacheSettings {
    let settings = &state.config.sections.auth_cache;
    DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

// the server has no shared cache assembly yet, so the endpoint evicts the local tier it installs here
#[cfg_attr(test, mutants::skip)]
fn local_invalidation(state: &Arc<ServerState>) -> Option<AuthInvalidation> {
    let settings = &state.config.sections.auth_cache;
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let dual = dual_settings(state);
    let cache = gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    );
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(cache);
    let counter_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    let cloned_counters = Arc::clone(&counters);
    let usage: Arc<dyn UsageInvalidationCache> = cloned_counters;
    let spend: Arc<dyn SpendCounterCache> = counters;
    Some(AuthInvalidation {
        auth,
        usage: Some(usage),
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: settings.management_object_ttl,
    })
}
