use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_end_users::defaults::{DefaultBudgetLookup, MemberBudgetError};
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::team_budget_admission::sources::DefaultBudgetSource;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;

// get_default_end_user_budget's rows, cache and configured proxy default, one lookup per call
pub(super) struct DefaultBudgets {
    pub(super) rows: Option<Arc<DatabaseEndUsers>>,
    pub(super) cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub(super) max_end_user_budget_id: Option<String>,
}

#[async_trait]
impl KeyDefaultBudgetSource for DefaultBudgets {
    async fn key_default_budget(
        &self,
        key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        let lookup = DefaultBudgetLookup {
            rows: self.rows.as_deref(),
            cache: self.cache.as_ref(),
            max_end_user_budget_id: self.max_end_user_budget_id.as_deref(),
        };
        lookup
            .default_end_user_budget(Some(key_end_user_budget_id))
            .await
    }
}

#[async_trait]
impl DefaultBudgetSource for DefaultBudgets {
    async fn team_member_default(
        &self,
        budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        let lookup = DefaultBudgetLookup {
            rows: self.rows.as_deref(),
            cache: self.cache.as_ref(),
            max_end_user_budget_id: self.max_end_user_budget_id.as_deref(),
        };
        lookup.team_member_default_budget(budget_id).await
    }
}
