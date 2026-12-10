use betterlite_auth::auth_invalidation::ports::SpendCounterCache;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_server_base::team_access::access::is_team_admin;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use tracing::warn;

use crate::key_spend_reset::counters::set_spend_counter;
use crate::key_spend_reset::error::KeySpendResetError;
use crate::key_spend_reset::ports::{KeyEviction, KeyRows, ResetClock, ResetTeams};
use crate::key_spend_reset::record::{KeyRecord, ResetSpendResponse, UpdatedKey};
use crate::key_spend_reset::value::{advance_windows, validate_reset_value};

// The request handler's arguments: the path target, its decoded amount and the accepted audit header.
pub struct ResetCall<'call> {
    pub key: &'call str,
    pub reset_to: Decimal,
    // the wrapper accepts litellm-changed-by; this handler records no audit row from it
    pub changed_by: Option<&'call str>,
}

// One reset_key_spend_fn call, with every production collaborator behind a port.
pub struct KeySpendReset<'deps> {
    // None is prisma_client None, checked before any other collaborator runs
    pub rows: Option<&'deps dyn KeyRows>,
    pub teams: &'deps dyn ResetTeams,
    pub spend: &'deps dyn SpendCounterCache,
    pub transport: &'deps dyn InvalidationTransport,
    pub eviction: &'deps dyn KeyEviction,
    pub clock: &'deps dyn ResetClock,
    pub timezone: &'deps TimeZoneDatabase,
}

pub struct SystemClock;

impl ResetClock for SystemClock {
    // wall clock glue: no test can pin the instant a mutation would change
    #[cfg_attr(test, mutants::skip)]
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

impl KeySpendReset<'_> {
    // The handler's ordered writes: read, validate, authorize, then the separate spend, counter and window writes.
    pub async fn reset(
        &self,
        caller: &TeamCaller,
        call: &ResetCall<'_>,
    ) -> Result<ResetSpendResponse, KeySpendResetError> {
        let rows = self.rows.ok_or(KeySpendResetError::NoDatabase)?;
        let (hashed, record) = resolve(rows, call).await?;
        let previous_spend = record.spend.unwrap_or(Decimal::ZERO);
        let budget_max_budget = record
            .litellm_budget_table
            .as_ref()
            .and_then(|budget| budget.max_budget);
        validate_reset_value(
            call.reset_to,
            previous_spend,
            record.max_budget,
            budget_max_budget,
        )?;
        self.authorize(caller, &record).await?;
        let updated = self
            .apply(rows, &hashed, call.reset_to, record.budget_limits.as_ref())
            .await?;
        self.invalidate(&hashed).await;
        Ok(ResetSpendResponse {
            key_hash: hashed,
            spend: call.reset_to,
            previous_spend,
            max_budget: updated.max_budget,
            budget_reset_at: updated.budget_reset_at,
        })
    }

    // The source's separate writes: the spend row, the lifetime counter, then the advanced windows.
    async fn apply(
        &self,
        rows: &dyn KeyRows,
        hashed: &str,
        reset_to: Decimal,
        stored: Option<&JsonData>,
    ) -> Result<UpdatedKey, KeySpendResetError> {
        let updated = rows
            .set_spend(hashed, reset_to)
            .await?
            .ok_or(KeySpendResetError::UpdateFailed)?;
        let counter_key = format!("spend:key:{hashed}");
        set_spend_counter(self.spend, self.transport, &counter_key, reset_to).await?;
        self.reset_windows(rows, hashed, stored).await?;
        Ok(updated)
    }

    // _delete_cache_key_object is best effort: its failure warns and never fails the reset.
    async fn invalidate(&self, hashed: &str) {
        if let Err(error) = self.eviction.evict(hashed).await {
            warn!(
                subject = hashed,
                %error,
                "Failed to invalidate cached key entry {hashed}; a stale key object may be served until its TTL expires: {error}"
            );
        }
    }

    // _check_proxy_or_team_admin_for_key: a proxy admin, else an admin of the key's own team.
    async fn authorize(
        &self,
        caller: &TeamCaller,
        record: &KeyRecord,
    ) -> Result<(), KeySpendResetError> {
        if caller.user_role == Some(UserRole::ProxyAdmin) {
            return Ok(());
        }
        let Some(team_id) = record.team_id.as_deref() else {
            return Err(KeySpendResetError::AccessDenied);
        };
        let team = self.teams.team(team_id).await?;
        if is_team_admin(caller, &team.team.fields.base) {
            return Ok(());
        }
        Err(KeySpendResetError::AccessDenied)
    }

    // _reset_key_budget_windows: persist every advanced boundary before zeroing any window counter.
    async fn reset_windows(
        &self,
        rows: &dyn KeyRows,
        hashed: &str,
        stored: Option<&JsonData>,
    ) -> Result<(), KeySpendResetError> {
        let Some(advanced) = advance_windows(stored, self.clock, self.timezone)? else {
            return Ok(());
        };
        rows.set_budget_limits(hashed, advanced.storage.as_str())
            .await?;
        for duration in advanced.durations {
            let counter_key = format!("spend:key:{hashed}:window:{duration}");
            set_spend_counter(self.spend, self.transport, &counter_key, Decimal::ZERO).await?;
        }
        Ok(())
    }
}

// The substring hash rule, then find_unique with the budget relation included.
async fn resolve(
    rows: &dyn KeyRows,
    call: &ResetCall<'_>,
) -> Result<(String, KeyRecord), KeySpendResetError> {
    let hashed = if call.key.contains("sk") {
        hash_token(call.key)
    } else {
        call.key.to_owned()
    };
    let record = rows
        .find_key(&hashed)
        .await?
        .ok_or_else(|| KeySpendResetError::KeyNotFound {
            key: shown_key(call.key),
        })?;
    Ok((hashed, record))
}

// The 404 names the target without echoing a secret: a supplied token is redacted like B779's.
fn shown_key(key: &str) -> String {
    if key.contains("sk") {
        "[REDACTED]".to_owned()
    } else {
        key.to_owned()
    }
}
