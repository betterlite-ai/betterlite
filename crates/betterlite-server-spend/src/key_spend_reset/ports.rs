use async_trait::async_trait;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use crate::key_spend_reset::error::KeySpendResetError;
use crate::key_spend_reset::record::{KeyRecord, UpdatedKey};

// The three Prisma calls the handler makes against LiteLLM_VerificationToken.
#[async_trait]
pub trait KeyRows: Send + Sync {
    async fn find_key(&self, hashed: &str) -> Result<Option<KeyRecord>, KeySpendResetError>;
    async fn set_spend(
        &self,
        hashed: &str,
        spend: Decimal,
    ) -> Result<Option<UpdatedKey>, KeySpendResetError>;
    async fn set_budget_limits(&self, hashed: &str, limits: &str)
    -> Result<(), KeySpendResetError>;
}

// get_team_object(check_db_only=True): the team the authorization gate reads.
#[async_trait]
pub trait ResetTeams: Send + Sync {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, KeySpendResetError>;
}

// _delete_cache_key_object is best-effort; a reported failure is warned about and never fails the reset.
#[async_trait]
pub trait KeyEviction: Send + Sync {
    async fn evict(&self, hashed: &str) -> Result<(), KeySpendResetError>;
}

pub trait ResetClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}
