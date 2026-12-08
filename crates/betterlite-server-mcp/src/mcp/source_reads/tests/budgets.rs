use async_trait::async_trait;
use betterlite_auth::auth_end_users::defaults::MemberBudgetError;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::team_budget_admission::sources::{DefaultBudgetSource, MembershipSource};
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Budgets {
    pub calls: Mutex<Vec<String>>,
}
#[async_trait]
impl SpendReader for Budgets {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        self.calls
            .lock()
            .unwrap()
            .push(query.counter_key.to_owned());
        Ok(query.fallback_spend)
    }
}
#[async_trait]
impl MembershipSource for Budgets {
    async fn team_membership(
        &self,
        _user: &str,
        _team: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(None)
    }
}
#[async_trait]
impl DefaultBudgetSource for Budgets {
    async fn team_member_default(
        &self,
        _id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        Ok(None)
    }
}
impl DurationParser for Budgets {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}
