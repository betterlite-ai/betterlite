use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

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
pub enum Failure {
    Read,
    Write,
    Archive,
    Delete,
    Cache,
}

#[derive(Debug, Deserialize)]
pub struct SessionSeed {
    pub token: Option<String>,
    pub user_id: String,
    pub team_id: String,
}

// The case's database, collaborators and effect log, shared by every step of one helper call.
pub struct World {
    effects: Mutex<Vec<String>>,
    password: Mutex<Option<String>>,
    rows: Mutex<Vec<LiteLLMVerificationToken>>,
    failures: Mutex<BTreeSet<Failure>>,
    breached: AtomicBool,
    breach_enabled: AtomicBool,
}

impl World {
    pub fn new(seeds: &[SessionSeed]) -> Result<Self, Box<HelperError>> {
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

    pub fn seed_password(&self, stored: Option<&str>) {
        let mut password = self.password.lock().unwrap_or_else(PoisonError::into_inner);
        *password = stored.map(|value| format!("scrypt:test:{value}"));
    }

    pub fn configure(&self, failures: &[Failure], breached: bool, breach_enabled: bool) {
        let mut current = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        current.clear();
        current.extend(failures.iter().copied());
        self.breached.store(breached, Ordering::Relaxed);
        self.breach_enabled.store(breach_enabled, Ordering::Relaxed);
    }

    pub fn effects(&self) -> Vec<String> {
        let effects = self.effects.lock().unwrap_or_else(PoisonError::into_inner);
        effects.clone()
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

fn tokens_text(tokens: &[String]) -> String {
    tokens.join(",")
}

#[async_trait]
impl UserPasswords for World {
    async fn stored_password(&self, _user_id: &str) -> Result<Option<String>, UiSessionError> {
        let password = self.password.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(password.clone())
    }

    async fn write_password(&self, user_id: &str, hash: &str) -> Result<(), UiSessionError> {
        if self.failing(Failure::Write) {
            return Err(UiSessionError::Store(StoreError::without_source(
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
        if self.failing(Failure::Read) {
            return Err(UiSessionError::Store(StoreError::without_source(
                "session read",
            )));
        }
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        let selected = rows
            .iter()
            .filter(|row| {
                row.user_id.as_deref() == Some(user_id)
                    && row.team_id.as_deref() == Some(UI_TEAM_ID)
            })
            .cloned()
            .collect();
        Ok(selected)
    }

    async fn find_session(
        &self,
        hashed_token: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError> {
        if self.failing(Failure::Read) {
            return Err(UiSessionError::Store(StoreError::without_source(
                "session read",
            )));
        }
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        let found = rows
            .iter()
            .find(|row| {
                row.token
                    .as_ref()
                    .is_some_and(|token| token.expose_secret() == hashed_token)
            })
            .cloned();
        Ok(found)
    }

    async fn delete_sessions(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        if self.failing(Failure::Delete) {
            return Err(UiSessionError::Store(StoreError::without_source(
                "session delete",
            )));
        }
        self.record(format!("delete:{}", tokens_text(hashed_tokens)));
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        rows.retain(|row| match row.token.as_ref() {
            Some(token) => !hashed_tokens
                .iter()
                .any(|deleted| deleted == token.expose_secret()),
            None => true,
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
            return Err(UiSessionError::Store(StoreError::without_source("archive")));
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
        self.record(format!("archive:{}:{changed}", tokens_text(&tokens)));
        Ok(())
    }
}

#[async_trait]
impl SessionEviction for World {
    async fn evict(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        if self.failing(Failure::Cache) {
            return Err(UiSessionError::Store(StoreError::without_source(
                "cache eviction",
            )));
        }
        self.record(format!("evict:{}", tokens_text(hashed_tokens)));
        Ok(())
    }
}

#[async_trait]
impl PasswordHashing for World {
    async fn hash(&self, password: &SecretString) -> Result<String, UiSessionError> {
        Ok(format!("scrypt:test:{}", password.expose_secret()))
    }

    async fn verify(&self, password: &SecretString, stored: &str) -> bool {
        stored == format!("scrypt:test:{}", password.expose_secret())
    }
}

#[async_trait]
impl BreachScreening for World {
    async fn validate_not_breached(&self, _password: &SecretString) -> Result<(), PasswordError> {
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
