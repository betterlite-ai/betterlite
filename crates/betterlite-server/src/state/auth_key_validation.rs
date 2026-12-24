use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_key_validation::ports::EndUserModelBudgetLimiter;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::{UserDefaultsSource, UserLookup};
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use num_traits::ToPrimitive as _;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::auth_resource_grants;
use crate::state::creation_defaults::CreationDefaults;
use crate::state::shared::Shared;

// B735's user read throttle lasts DEFAULT_IN_MEMORY_TTL, whose loader default this mirrors when the parsed value cannot fall back.
const FALLBACK_DB_CACHE_EXPIRY: i64 = 5;
// B736's last_db_access_time bound
const CADENCE_MAX_SIZE: usize = 100;

// The settings validate_resolved_virtual_key reads, plus the user lookup the slot builds once the proxy owns a database.
pub struct Slot {
    pub(crate) has_database: bool,
    pub(crate) has_router: bool,
    pub(crate) global_max_budget: Decimal,
    pub(crate) minimum_custom_key_length: i64,
    pub(crate) global_alert_emails: Option<BTreeMap<String, JsonData>>,
    pub(crate) alert_fraction: Money,
    pub(crate) throttle_pct: Option<f64>,
    // a stored litellm_settings row replaces the startup throttle from the next request, read through the config file's parse
    pub(crate) overrides: Arc<RuntimeOverrides>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) db_cache_expiry: i64,
    pub(crate) users: Mutex<Installed>,
    pub(crate) end_user_limiter: Arc<dyn EndUserModelBudgetLimiter>,
}

pub(crate) enum Installed {
    Unbuilt,
    Absent,
    Ready(Arc<UserLookup>),
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let alerts = &config.sections.auth_key_budgets;
        Self {
            has_database: auth_resource_grants::Slot::new(config, shared).database,
            has_router: !config.model_list.is_empty(),
            global_max_budget: config.sections.auth_key_validation.max_budget,
            minimum_custom_key_length: config
                .sections
                .auth_context_sources
                .minimum_custom_key_length,
            global_alert_emails: alerts.default_alert_emails.clone(),
            alert_fraction: Money::from_f64(alerts.alert_fraction),
            throttle_pct: config.sections.budget_primitives.throttle_pct,
            overrides: Arc::clone(&shared.config_sync.runtime_overrides),
            environment: shared.environment.clone(),
            db_cache_expiry: config
                .sections
                .auth_prefetch
                .organization_ttl
                .to_i64()
                .unwrap_or(FALLBACK_DB_CACHE_EXPIRY),
            users: Mutex::new(Installed::Unbuilt),
            end_user_limiter: shared.budget.end_user_limiter(),
        }
    }

    // The lookup is built once per state, from the configured expiry and the database the CLI writer resolves.
    #[must_use]
    pub fn user_lookup(
        &self,
        state: &Arc<ServerState>,
        tasks: Option<&TaskTracker>,
    ) -> Option<Arc<UserLookup>> {
        let mut installed = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(&*installed, Installed::Unbuilt) {
            *installed =
                build_user_lookup(self, state, tasks).map_or(Installed::Absent, Installed::Ready);
        }
        match &*installed {
            Installed::Ready(lookup) => Some(Arc::clone(lookup)),
            Installed::Absent | Installed::Unbuilt => None,
        }
    }
}

fn build_user_lookup(
    slot: &Slot,
    state: &Arc<ServerState>,
    tasks: Option<&TaskTracker>,
) -> Option<Arc<UserLookup>> {
    let store = cli_writer_store(state)?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok()?;
    let deadline = state.config.sections.database_failures.deadline_seconds;
    // get_user_object reads litellm.default_internal_user_params per create, which a stored row sets
    let defaults: Arc<dyn UserDefaultsSource> =
        Arc::<CreationDefaults>::clone(&state.creation_defaults);
    let tracker = Arc::new(DbLookupStallTracker {
        clock: DatabaseClock,
        last_hit: Mutex::new(None),
    });
    let database = Arc::new(DatabaseUserStore {
        reader: store.as_ref().clone(),
        writer: store.as_ref().clone(),
        availability: Arc::new(Availability::default()),
        default_deadline_seconds: deadline,
        tracker,
        tasks: tasks.map_or_else(TaskTracker::new, TaskTracker::clone),
    });
    Some(Arc::new(UserLookup {
        cache: Arc::new(UncachedUsers),
        store: Some(database),
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        db_cache_expiry: slot.db_cache_expiry,
        budget_reset: Arc::new(UnwiredReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: tasks.map_or_else(TaskTracker::new, TaskTracker::clone),
        defaults: Some(defaults),
        redactor: Arc::new(redactor),
    }))
}

// B733's cache is installed with the key cache; until then every user read reaches the database and the cadence alone throttles a miss.
struct UncachedUsers;

#[async_trait]
impl UserCache for UncachedUsers {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }
}

// B2317 computes the reset time, and validation never creates a user, so this port refuses instead of inventing one.
struct UnwiredReset;

impl BudgetResetCalculator for UnwiredReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("the budget reset time is not wired yet"))
    }
}
