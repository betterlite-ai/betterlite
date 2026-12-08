use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use rust_decimal::Decimal;

use super::events::{EventLog, EventLogAccess as _};
use super::rows;
use crate::team_member_budgets::error::TeamMemberBudgetError;
use crate::team_member_budgets::ports::{
    MemberBudgetAudit, MemberBudgetAuditEntry, MemberSpendInvalidation, TeamMembershipBackfill,
};

pub(crate) struct FakeBackfill {
    log: EventLog,
    rows: Mutex<Vec<LiteLLMTeamMembership>>,
    create_calls: Mutex<Vec<(Vec<String>, String)>>,
    heal_calls: Mutex<Vec<(String, String)>>,
}

impl FakeBackfill {
    pub(crate) const fn new(log: EventLog) -> Self {
        Self {
            log,
            rows: Mutex::new(Vec::new()),
            create_calls: Mutex::new(Vec::new()),
            heal_calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn seed(&self, membership: LiteLLMTeamMembership) {
        let mut rows = self.rows.lock().expect("backfill rows");
        rows.retain(|row| row.team_id != membership.team_id || row.user_id != membership.user_id);
        rows.push(membership);
        drop(rows);
    }

    pub(crate) fn rows(&self) -> Vec<LiteLLMTeamMembership> {
        let rows = self.rows.lock().expect("backfill rows");
        let recorded = rows.clone();
        drop(rows);
        recorded
    }

    pub(crate) fn create_calls(&self) -> Vec<(Vec<String>, String)> {
        let calls = self.create_calls.lock().expect("create calls");
        let recorded = calls.clone();
        drop(calls);
        recorded
    }

    pub(crate) fn heal_calls(&self) -> Vec<(String, String)> {
        let calls = self.heal_calls.lock().expect("heal calls");
        let recorded = calls.clone();
        drop(calls);
        recorded
    }

    pub(crate) fn budget_of(&self, team_id: &str, user_id: &str) -> Option<String> {
        self.backfill_rows(team_id)
            .into_iter()
            .find(|membership| membership.user_id == user_id)
            .and_then(|membership| membership.budget_id)
    }

    pub(crate) fn users_with_budget(&self, team_id: &str, budget_id: &str) -> Vec<String> {
        self.backfill_rows(team_id)
            .into_iter()
            .filter(|membership| membership.budget_id.as_deref() == Some(budget_id))
            .map(|membership| membership.user_id)
            .collect()
    }

    fn backfill_rows(&self, team_id: &str) -> Vec<LiteLLMTeamMembership> {
        let rows = self.rows.lock().expect("backfill rows");
        let found: Vec<LiteLLMTeamMembership> = rows
            .iter()
            .filter(|membership| membership.team_id == team_id)
            .cloned()
            .collect();
        drop(rows);
        found
    }

    fn record_create(&self, team_id: &str, user_ids: &[String], budget_id: &str) {
        self.log
            .record(format!("create_missing:{team_id}:{}", user_ids.join(",")));
        self.create_calls
            .lock()
            .expect("create calls")
            .push((user_ids.to_vec(), budget_id.to_owned()));
    }

    fn record_heal(&self, team_id: &str, budget_id: &str) {
        self.log.record(format!("heal:{team_id}:{budget_id}"));
        self.heal_calls
            .lock()
            .expect("heal calls")
            .push((team_id.to_owned(), budget_id.to_owned()));
    }
}

#[async_trait]
impl TeamMembershipBackfill for FakeBackfill {
    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError> {
        self.log.record(format!("backfill-read:{team_id}"));
        Ok(self.backfill_rows(team_id))
    }

    async fn create_missing(
        &self,
        team_id: &str,
        user_ids: &[String],
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError> {
        self.record_create(team_id, user_ids, budget_id);
        let mut rows = self.rows.lock().expect("backfill rows");
        let mut created = 0_u64;
        for user_id in user_ids {
            let exists = rows
                .iter()
                .any(|membership| membership.team_id == team_id && membership.user_id == *user_id);
            if !exists {
                rows.push(rows::membership(team_id, user_id, Some(budget_id), None));
                created = created.saturating_add(1);
            }
        }
        Ok(created)
    }

    async fn heal_nulls(
        &self,
        team_id: &str,
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError> {
        self.record_heal(team_id, budget_id);
        let mut healed = 0_u64;
        for membership in self.rows.lock().expect("backfill rows").iter_mut() {
            if membership.team_id == team_id && membership.budget_id.is_none() {
                membership.budget_id = Some(budget_id.to_owned());
                healed = healed.saturating_add(1);
            }
        }
        Ok(healed)
    }
}

pub(crate) struct FakeInvalidation {
    log: EventLog,
    calls: Mutex<Vec<(String, String)>>,
    fail: AtomicBool,
}

impl FakeInvalidation {
    pub(crate) const fn new(log: EventLog) -> Self {
        Self {
            log,
            calls: Mutex::new(Vec::new()),
            fail: AtomicBool::new(false),
        }
    }

    pub(crate) fn fail_next(&self) {
        self.fail.store(true, Ordering::Relaxed);
    }

    pub(crate) fn calls(&self) -> Vec<(String, String)> {
        let calls = self.calls.lock().expect("invalidation calls");
        let recorded = calls.clone();
        drop(calls);
        recorded
    }
}

#[async_trait]
impl MemberSpendInvalidation for FakeInvalidation {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), InvalidationError> {
        self.log.record(format!("invalidate:{user_id}"));
        self.calls
            .lock()
            .expect("invalidation calls")
            .push((user_id.to_owned(), team_id.to_owned()));
        if self.fail.swap(false, Ordering::Relaxed) {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordedAudit {
    pub(crate) team_id: String,
    pub(crate) changed_by: Option<String>,
    pub(crate) proxy_admin: Option<String>,
    pub(crate) user_id: Option<String>,
    pub(crate) before: String,
    pub(crate) after: String,
}

pub(crate) struct FakeAudit {
    log: EventLog,
    entries: Mutex<Vec<RecordedAudit>>,
}

impl FakeAudit {
    pub(crate) const fn new(log: EventLog) -> Self {
        Self {
            log,
            entries: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn entries(&self) -> Vec<RecordedAudit> {
        let entries = self.entries.lock().expect("audit entries");
        let recorded = entries.clone();
        drop(entries);
        recorded
    }
}

#[async_trait]
impl MemberBudgetAudit for FakeAudit {
    async fn record(&self, entry: MemberBudgetAuditEntry<'_>) {
        self.log.record("audit".to_owned());
        self.entries
            .lock()
            .expect("audit entries")
            .push(RecordedAudit {
                team_id: entry.team_id.to_owned(),
                changed_by: entry.litellm_changed_by.map(str::to_owned),
                proxy_admin: entry.litellm_proxy_admin_name.map(str::to_owned),
                user_id: entry.caller.user_id.clone(),
                before: entry.before_value.to_owned(),
                after: entry.after_value.to_owned(),
            });
    }
}
