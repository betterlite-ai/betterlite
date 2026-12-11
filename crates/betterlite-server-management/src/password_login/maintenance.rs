use super::error::LoginError;
use super::ports::LoginRows;
use crate::password_policy::breach::BreachChecker;
use crate::ui_sessions::ports::PasswordHashing;
use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use chrono::{DateTime, TimeDelta, Utc};
use secrecy::{ExposeSecret as _, SecretString};

#[must_use]
pub fn breach_recheck_due(checked: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    checked.is_none_or(|last| now.signed_duration_since(last) >= TimeDelta::hours(24))
}

pub struct Maintenance<'service> {
    pub hashing: &'service dyn PasswordHashing,
    pub breach: &'service dyn LoginBreachCheck,
    pub rehash_rows: Option<&'service dyn LoginRows>,
    pub clock: &'service (dyn Fn() -> DateTime<Utc> + Send + Sync),
}

impl Maintenance<'_> {
    pub async fn update(
        &self,
        user: &LiteLLMUserTable,
        password: &SecretString,
        rows: &dyn LoginRows,
    ) -> Result<bool, LoginError> {
        if let Some(stored) = &user.password
            && !stored.expose_secret().starts_with("scrypt:")
            && let Some(writer) = self.rehash_rows
        {
            let hash = SecretString::from(self.hashing.hash_password(password).await?);
            writer.rehash(&user.user_id, &hash).await?;
        }
        if !self.breach.enabled()
            || !breach_recheck_due(
                user.last_breach_check_at.map(|timestamp| timestamp.utc()),
                (self.clock)(),
            )
        {
            return Ok(false);
        }
        let breached = self.breach.is_breached(password).await;
        if let Err(_error) = rows.stamp(&user.user_id, (self.clock)(), breached).await {
            tracing::warn!("Login-time breach screening could not update the user");
        }
        Ok(breached)
    }
}

#[async_trait]
pub trait LoginBreachCheck: Send + Sync {
    fn enabled(&self) -> bool;
    async fn is_breached(&self, password: &SecretString) -> bool;
}

#[async_trait]
impl LoginBreachCheck for BreachChecker {
    fn enabled(&self) -> bool {
        self.enabled
    }
    async fn is_breached(&self, password: &SecretString) -> bool {
        self.is_breached(password).await
    }
}
