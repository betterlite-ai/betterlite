use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_base::management_rbac::{FeatureAccessError, FeatureName};
use betterlite_server_mcp::agent_daily_activity::error::AgentActivityError;
use betterlite_server_mcp::agent_daily_activity::scope::AgentActivityScope;
use tokio_util::task::TaskTracker;

use super::agent::AgentScopes;

struct NoCachedUsers;

#[async_trait]
impl UserCache for NoCachedUsers {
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
        60.0_f64
    }
}

struct NoReset;

impl BudgetResetCalculator for NoReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new(
            "a lookup with no store behind it never computes a reset time",
        ))
    }
}

// the lookup tests and oracle cases hand EntityScopeContext: no user store, so only admin team reads skip it
pub fn user_lookup() -> Result<UserLookup, RedactionError> {
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?);
    Ok(UserLookup {
        cache: Arc::new(NoCachedUsers),
        store: None,
        cadence: Arc::new(Cadence::new(60, Arc::new(WallClock))),
        db_cache_expiry: 60,
        budget_reset: Arc::new(NoReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor,
    })
}

pub struct DisabledAgents;

impl AgentScopes for DisabledAgents {
    async fn resolve_agents(
        &self,
        _: Option<Vec<String>>,
        _: &UserAPIKeyAuth,
    ) -> Result<AgentActivityScope, AgentActivityError> {
        Err(AgentActivityError::Feature(FeatureAccessError::Disabled(
            FeatureName::Agents,
        )))
    }
}
