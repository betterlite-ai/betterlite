use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{AuthInvalidationCache, SpendCounterCache};
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::message::Invalidation;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::types::Config;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_member_resets::ports::{
    ResetAccess, ResetInvalidation, ResetTeamDefaults, ResetTeams,
};
use betterlite_server_spend::team_budget_source::{
    TeamMemberBudgetSource, member_budget_source, team_default_budget_id,
};
use rust_decimal::Decimal;

// the memory tiers expire by wall time, like every other gateway cache in the server
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const ACCESS_GROUP_TTL_SECONDS: f64 = 60.0;

// B734's invalidate_team_member_spend, with the membership in-flight registry this route owns.
pub(super) struct GatewaySpendReset {
    invalidation: Option<AuthInvalidation>,
    inflight: MembershipInflight<()>,
}

impl GatewaySpendReset {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(config: &Config) -> Self {
        Self {
            invalidation: build(config),
            inflight: MembershipInflight::default(),
        }
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ResetInvalidation for GatewaySpendReset {
    async fn member_spend(
        &self,
        user_id: &str,
        team_id: &str,
        new_spend: Option<Decimal>,
    ) -> Result<(), InvalidationError> {
        let Some(invalidation) = self.invalidation.as_ref() else {
            return Err(InvalidationError::Memory(Box::new(
                BackendError::Unsupported("the spend counter cache is not built"),
            )));
        };
        invalidation
            .invalidate_team_member_spend(&self.inflight, user_id, team_id, new_spend)
            .await
    }
}

#[cfg_attr(test, mutants::skip)]
fn build(config: &Config) -> Option<AuthInvalidation> {
    let settings = config.sections.auth_cache;
    let clock: Clock = Arc::new(wall_clock);
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(gateway_cache(
        Arc::new(memory(Arc::clone(&clock))?),
        Arc::new(memory(clock)?),
        None,
        dual,
        settings.management_object_ttl,
    ));
    let spend: Arc<dyn SpendCounterCache> = Arc::new(DualCache::new(
        Arc::new(memory(Arc::new(wall_clock))?),
        None,
        dual,
    ));
    Some(AuthInvalidation {
        auth,
        usage: None,
        spend,
        transport: Arc::new(LocalBroadcast),
        clock: Arc::new(SystemClock),
        access_group_ttl: ACCESS_GROUP_TTL_SECONDS,
    })
}

#[cfg_attr(test, mutants::skip)]
fn memory(clock: Clock) -> Option<LocalMemoryOps> {
    LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock).ok()
}

#[cfg_attr(test, mutants::skip)]
fn wall_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}

// Without a pubsub endpoint the transport only evicts this process's copies, the same local half
// LiteLLM's evict_and_broadcast runs before it publishes.
struct LocalBroadcast;

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl InvalidationTransport for LocalBroadcast {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, cache_keys: &[String], local: &dyn LocalEviction) {
        for cache_key in cache_keys {
            let invalidation = Invalidation {
                cache_key: cache_key.clone(),
                new_value: None,
                ttl: None,
            };
            if let Err(error) = local.apply(invalidation) {
                tracing::warn!(
                    subject = cache_key.as_str(),
                    error = %error,
                    "Failed to evict cached entry {cache_key}; a stale object may be served until its TTL expires: {error}"
                );
            }
        }
    }
}

// B800 over the server's user lookup; a lookup the server has not built denies every caller.
pub(super) struct LookupAccess {
    pub(super) access: Option<TeamAccess>,
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ResetAccess for LookupAccess {
    async fn allows(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTableCachedObj,
    ) -> Result<bool, TeamAccessError> {
        let Some(access) = self.access.as_ref() else {
            return Ok(false);
        };
        access
            .allows(caller, &team.team.fields.base, &TEAM_OR_ORG_ADMIN)
            .await
    }
}

// B10151's metadata view and budget source, which this task calls rather than owns.
pub(super) struct BudgetDefaults;

#[cfg_attr(test, mutants::skip)]
impl ResetTeamDefaults for BudgetDefaults {
    fn default_budget_id(&self, team: &LiteLLMTeamTableCachedObj) -> Option<String> {
        team_default_budget_id(team.team.fields.base.metadata.as_ref()).map(str::to_owned)
    }

    fn budget_source(&self, budget_id: Option<&str>, default_budget_id: Option<&str>) -> String {
        match member_budget_source(budget_id, default_budget_id) {
            TeamMemberBudgetSource::TeamDefault => "team_default".to_owned(),
            TeamMemberBudgetSource::Custom => "custom".to_owned(),
            TeamMemberBudgetSource::NoBudget => "none".to_owned(),
        }
    }
}

// The team read only runs after the database check, so the no-database answer is B737's own.
pub(super) struct MissingTeams;

pub(super) static MISSING_TEAMS: MissingTeams = MissingTeams;

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ResetTeams for MissingTeams {
    async fn team(&self, _team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        Err(TeamLookupError::NoDatabase)
    }
}
