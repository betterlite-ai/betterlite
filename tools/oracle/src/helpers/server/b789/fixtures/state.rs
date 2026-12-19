use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use betterlite_server_management::password_policy::error::PasswordError;
use betterlite_server_management::ui_sessions::error::{StoreError, UiSessionError};
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, SessionEviction, UiSessionAudit,
    UiSessionRows, UserPasswords,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    Read,
    Write,
    Archive,
    Delete,
    Cache,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SessionSeed {
    pub(crate) token: Option<String>,
    pub(crate) user_id: String,
    pub(crate) team_id: String,
}

// The case's breach flags: whether the policy screens and whether the password is breached.
#[derive(Clone, Copy)]
pub(crate) struct Screening {
    pub(crate) breached: bool,
    pub(crate) enabled: bool,
}

// The case's database, collaborators and effect log, shared by every step of one helper call.
pub(crate) struct World {
    effects: Mutex<Vec<String>>,
    password: Mutex<Option<String>>,
    rows: Mutex<Vec<LiteLLMVerificationToken>>,
    failures: Mutex<BTreeSet<Failure>>,
    breached: AtomicBool,
    breach_enabled: AtomicBool,
}

impl World {
    pub(crate) fn new(seeds: &[SessionSeed]) -> Result<Self, Box<HelperError>> {
        let mut rows = Vec::with_capacity(seeds.len());
        for seed in seeds {
            rows.push(session_row(seed)?);
        }
        Ok(Self {
            effects: Mutex::new(Vec::new()),
            password: Mutex::new(None),
            rows: Mutex::new(rows),
            failures: Mutex::new(BTreeSet::new()),
            breached: AtomicBool::new(false),
            breach_enabled: AtomicBool::new(false),
        })
    }

    pub(crate) fn seed_password(&self, stored: Option<&str>) {
        let mut password = self.password.lock().unwrap_or_else(PoisonError::into_inner);
        *password = stored.map(|value| format!("scrypt:test:{value}"));
    }

    pub(crate) fn configure(&self, failures: &[Failure], screening: Screening) {
        let mut current = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        current.clear();
        current.extend(failures.iter().copied());
        drop(current);
        self.breached.store(screening.breached, Ordering::Relaxed);
        self.breach_enabled
            .store(screening.enabled, Ordering::Relaxed);
    }

    pub(crate) fn effects(&self) -> Vec<String> {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, effect: String) {
        let mut effects = self.effects.lock().unwrap_or_else(PoisonError::into_inner);
        effects.push(effect);
    }

    fn failing(&self, failure: Failure) -> bool {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&failure)
    }

    fn readable_rows(
        &self,
    ) -> Result<MutexGuard<'_, Vec<LiteLLMVerificationToken>>, UiSessionError> {
        if self.failing(Failure::Read) {
            return Err(UiSessionError::from(StoreError::without_source(
                "session read",
            )));
        }
        Ok(self.rows.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn record_or_fail(
        &self,
        failure: Failure,
        stage: &str,
        effect: String,
    ) -> Result<(), UiSessionError> {
        if self.failing(failure) {
            return Err(UiSessionError::from(StoreError::without_source(stage)));
        }
        self.record(effect);
        Ok(())
    }
}

fn session_row(seed: &SessionSeed) -> Result<LiteLLMVerificationToken, Box<HelperError>> {
    let value = json!({
        "token": &seed.token,
        "user_id": &seed.user_id,
        "team_id": &seed.team_id,
    });
    let row = serde_json::from_value(value)?;
    Ok(row)
}

#[async_trait]
impl UserPasswords for World {
    async fn stored_password(&self, _user_id: &str) -> Result<Option<String>, UiSessionError> {
        let password = self.password.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(password.clone())
    }

    async fn write_password(&self, user_id: &str, hash: &str) -> Result<(), UiSessionError> {
        if self.failing(Failure::Write) {
            return Err(UiSessionError::from(StoreError::without_source(
                "user write",
            )));
        }
        let mut password = self.password.lock().unwrap_or_else(PoisonError::into_inner);
        *password = Some(hash.to_owned());
        drop(password);
        self.record(format!("password-write:{user_id}"));
        Ok(())
    }
}

#[async_trait]
impl UiSessionRows for World {
    async fn sessions_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError> {
        let rows = self.readable_rows()?;
        Ok(rows
            .iter()
            .filter(|row| {
                row.user_id.as_deref() == Some(user_id)
                    && row.team_id.as_deref() == Some(UI_TEAM_ID)
            })
            .cloned()
            .collect())
    }

    async fn find_session(
        &self,
        hashed_token: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError> {
        let rows = self.readable_rows()?;
        Ok(rows
            .iter()
            .find(|row| {
                row.token
                    .as_ref()
                    .is_some_and(|token| token.expose_secret() == hashed_token)
            })
            .cloned())
    }

    async fn delete_sessions(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        self.record_or_fail(
            Failure::Delete,
            "session delete",
            format!("delete:{}", hashed_tokens.join(",")),
        )?;
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|row| {
                row.token.as_ref().is_none_or(|token| {
                    !hashed_tokens
                        .iter()
                        .any(|deleted| deleted == token.expose_secret())
                })
            });
        Ok(())
    }
}

#[async_trait]
impl SessionArchive for World {
    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), UiSessionError> {
        if self.failing(Failure::Archive) {
            return Err(UiSessionError::from(StoreError::without_source("archive")));
        }
        let tokens: Vec<String> = rows
            .iter()
            .filter_map(|row| {
                row.token
                    .as_ref()
                    .map(|token| token.expose_secret().to_owned())
            })
            .collect();
        let changed = litellm_changed_by.unwrap_or_default();
        self.record(format!("archive:{}:{changed}", tokens.join(",")));
        Ok(())
    }
}

#[async_trait]
impl SessionEviction for World {
    async fn evict(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        self.record_or_fail(
            Failure::Cache,
            "cache eviction",
            format!("evict:{}", hashed_tokens.join(",")),
        )
    }
}

#[async_trait]
impl PasswordHashing for World {
    async fn hash_password(&self, password: &SecretString) -> Result<String, UiSessionError> {
        Ok(format!("scrypt:test:{}", password.expose_secret()))
    }

    async fn verify_password(&self, password: &SecretString, stored: &str) -> bool {
        stored == format!("scrypt:test:{}", password.expose_secret())
    }
}

#[async_trait]
impl BreachScreening for World {
    async fn validate_password_not_breached(
        &self,
        _password: &SecretString,
    ) -> Result<(), PasswordError> {
        if self.breached.load(Ordering::Relaxed) && self.breach_enabled.load(Ordering::Relaxed) {
            return Err(PasswordError::Breached);
        }
        Ok(())
    }
}

#[async_trait]
impl UiSessionAudit for World {
    async fn create_object_audit_log(&self, entry: ObjectAuditLog<'_>) {
        let changed = entry.litellm_changed_by.unwrap_or_default();
        let admin = entry.litellm_proxy_admin_name.unwrap_or_default();
        let after = entry.after_value.unwrap_or_default();
        self.record(format!(
            "audit:{}:{}:{changed}:{admin}:{}:{after}",
            entry.object_id,
            entry.action.as_str(),
            entry.table_name.as_str()
        ));
    }
}
