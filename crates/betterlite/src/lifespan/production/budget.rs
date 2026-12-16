use super::ProductionStartup;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::ports::{StepError, StepResult};
use crate::lifespan::production::{
    GLOBAL_SPEND_DEADLINE_SECONDS, IN_MEMORY_CACHE_KIB, TEAM_BUDGET_DEADLINE_SECONDS,
};
use crate::startup_checks::presence::DatabasePresence;
use crate::startup_checks::proxy_budget::{ProxyBudget, seed_proxy_budget as seed_budget};
use crate::startup_checks::spend::warm_global_spend;
use crate::startup_checks::stores::budget_reset::BudgetResetPolicy;
use crate::startup_checks::stores::global_spend::DatabaseGlobalSpend;
use crate::startup_checks::stores::proxy_budget::DatabaseProxyBudget;
use crate::startup_checks::stores::team_budgets::DatabaseTeamBudgets;
use crate::startup_checks::team_budgets::update_default_team_budgets;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationSystemClock;
use betterlite_auth::auth_invalidation::ports::{AuthInvalidationCache, SpendCounterCache};
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_model_budgets::global_spend::{
    COORDINATOR_WAIT, GLOBAL_SPEND_LOG_PREFIX, GlobalSpendFetcher, ProxyBudgetAlert,
    ProxyBudgetAlertSink, ProxyBudgetRows,
};
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::auth_user_lookup::ports::BudgetResetCalculator;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::user_roles::UserRole;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_cache::disk::Clock as CacheClock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::types::Config;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DbGateClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::team_logging_controls::access::team_access;
use betterlite_server_management::team_member_budgets::ports::UuidHex;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
struct NoBudgetAlerts;
impl ProxyBudgetAlertSink for NoBudgetAlerts {
    fn schedule(&self, _alert: ProxyBudgetAlert) {}
}
pub(super) fn seed_proxy_budget(
    steps: &ProductionStartup,
    db: &DatabaseHandle,
    cfg: &Config,
) -> StepResult<()> {
    let reset: Arc<dyn BudgetResetCalculator> = Arc::new(BudgetResetPolicy {
        settings: cfg.sections.budget_reset.clone(),
        database: TimeZoneDatabase::from_env(),
        clock: Arc::new(InvalidationSystemClock),
    });
    let store = DatabaseProxyBudget {
        database: db.clone(),
        reset: Arc::clone(&reset),
        deadline_seconds: GLOBAL_SPEND_DEADLINE_SECONDS,
    };
    let budget = ProxyBudget {
        max_budget: cfg.sections.auth_key_validation.max_budget,
        budget_duration: budget_duration(cfg),
        database: DatabasePresence::Present,
    };
    seed_budget(&budget, Arc::new(store), reset, &steps.tasks)
        .map_err(|error| StepError::new("proxy_budget", error))
}
pub(super) fn warm_spend(
    steps: &ProductionStartup,
    db: &DatabaseHandle,
    cfg: &Config,
) -> StepResult<()> {
    let spend = build_global_spend(steps, db, cfg)?;
    warm_global_spend(
        cfg.sections.auth_key_validation.max_budget,
        DatabasePresence::Present,
        Arc::new(spend),
        &steps.tasks,
    );
    Ok(())
}
fn build_global_spend(
    steps: &ProductionStartup,
    db: &DatabaseHandle,
    cfg: &Config,
) -> StepResult<DatabaseGlobalSpend> {
    let built = GatewayAuthCache::build(&cfg.sections.auth_cache)
        .map_err(|error| StepError::new("warm_spend", error))?;
    let rows: Arc<dyn ProxyBudgetRows> = Arc::<PostgresStore>::clone(&db.store);
    let tasks = steps.tasks.clone();
    let prefix = GLOBAL_SPEND_LOG_PREFIX.to_owned();
    Ok(DatabaseGlobalSpend::new(
        Arc::new(built.cache),
        move |backend| GlobalSpendFetcher {
            rows,
            cache: backend,
            coordinator: EventDrivenCacheCoordinator::new(prefix, COORDINATOR_WAIT),
            tracker: Arc::new(DbLookupStallTracker {
                clock: DbGateClock,
                last_hit: Mutex::new(None),
            }),
            tasks,
            default_deadline_seconds: GLOBAL_SPEND_DEADLINE_SECONDS,
            alerts: Arc::new(NoBudgetAlerts),
        },
    ))
}
pub(super) async fn update_team_budgets(
    steps: &ProductionStartup,
    db: &DatabaseHandle,
    cfg: &Config,
) -> StepResult<()> {
    let lookup = &cfg.sections.auth_user_lookup;
    let Some(params) = lookup.default_internal_user_params.as_ref() else {
        return Ok(());
    };
    if !params.values.contains_key("teams") {
        return Ok(());
    }
    let Some(master_key) = steps.cached_master_key(cfg) else {
        let error = io::Error::other("master_key is required to update default team budgets");
        return Err(StepError::new("default_team_budgets", error));
    };
    let budgets = DatabaseTeamBudgets {
        database: db.clone(),
        reset: cfg.sections.budget_reset.clone(),
        zones: TimeZoneDatabase::from_env(),
        clock: Arc::new(InvalidationSystemClock),
        ids: Arc::new(UuidHex),
        access: Arc::new(team_access(None)),
        caller: TeamCaller {
            user_id: Some(String::from(LITELLM_PROXY_ADMIN_NAME)),
            user_role: Some(UserRole::ProxyAdmin),
            team_id: None,
            team_service_account: false,
        },
        expected_admin_token: SecretString::from(hash_token(master_key.expose_secret())),
        invalidation: Arc::new(build_invalidation(cfg)?),
        inflight: Arc::new(MembershipInflight::<MembershipLoad>::default()),
        deadline_seconds: TEAM_BUDGET_DEADLINE_SECONDS,
    };
    update_default_team_budgets(Some(params), &master_key, &budgets)
        .await
        .map_err(|error| StepError::new("default_team_budgets", error))
}
fn build_invalidation(cfg: &Config) -> StepResult<AuthInvalidation> {
    let settings = &cfg.sections.auth_cache;
    let built = GatewayAuthCache::build(settings)
        .map_err(|error| StepError::new("default_team_budgets", error))?;
    let clock: CacheClock = Arc::new(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        now.map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    });
    let spend_memory = LocalMemoryOps::new(IN_MEMORY_CACHE_KIB, clock)
        .map_err(|error| StepError::new("default_team_budgets", error))?;
    let spend: Arc<dyn SpendCounterCache> = Arc::new(DualCache::new(
        Arc::new(spend_memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(settings.gateway_memory_ttl),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    ));
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(built.cache);
    Ok(AuthInvalidation {
        auth,
        usage: None,
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationSystemClock),
        access_group_ttl: settings.management_object_ttl,
    })
}
fn budget_duration(config: &Config) -> Option<&str> {
    let ConfigValue::Object(litellm) = config.document.values.get("litellm_settings")? else {
        return None;
    };
    let Some(ConfigValue::Text(text)) = litellm.get("budget_duration") else {
        return None;
    };
    Some(text.as_str())
}
