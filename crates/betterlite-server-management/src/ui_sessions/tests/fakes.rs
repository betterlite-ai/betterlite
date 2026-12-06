use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::password_policy::error::PasswordError;
use crate::ui_sessions::error::{StoreError, UiSessionError};
use crate::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, SessionEviction, UiSessionAudit,
    UiSessionRows, UserPasswords,
};

pub(super) const UI_TEAM: &str = "litellm-dashboard";
pub(super) const OTHER_TEAM: &str = "team-other";
pub(super) const CALLER_TOKEN: &str = "hashed-caller-token";

pub(super) fn caller(team_id: &str, user_id: Option<&str>, token: Option<&str>) -> UserAPIKeyAuth {
    caller_with_metadata(team_id, user_id, token, &password_metadata())
}

pub(super) fn json_value(source: &str) -> JsonValue {
    serde_json::from_str(source).unwrap()
}

fn password_metadata() -> JsonValue {
    json_value(r#"{"login_method": "username_password"}"#)
}

#[derive(Serialize)]
struct AuthFields<'fields> {
    token: Option<&'fields str>,
    user_id: Option<&'fields str>,
    team_id: &'fields str,
    metadata: &'fields JsonValue,
}

// Both fixtures build one row of Litellm fields and deserialize it; only the target type differs.
fn from_fields<T>(
    token: Option<&str>,
    user_id: Option<&str>,
    team_id: &str,
    metadata: &JsonValue,
) -> T
where
    T: DeserializeOwned,
{
    let fields = AuthFields {
        token,
        user_id,
        team_id,
        metadata,
    };
    let value = serde_json::to_value(fields).unwrap();
    serde_json::from_value(value).unwrap()
}

pub(super) fn caller_with_metadata(
    team_id: &str,
    user_id: Option<&str>,
    token: Option<&str>,
    metadata: &JsonValue,
) -> UserAPIKeyAuth {
    let dict = from_fields(token, user_id, team_id, metadata);
    UserAPIKeyAuth::construct(AuthInput::Dict(dict)).unwrap()
}

pub(super) fn session_row(
    token: Option<&str>,
    user_id: &str,
    team_id: &str,
    metadata: &JsonValue,
) -> LiteLLMVerificationToken {
    from_fields(token, Some(user_id), team_id, metadata)
}

pub(super) fn token_of(row: &LiteLLMVerificationToken) -> String {
    row.token
        .as_ref()
        .map(|token| token.expose_secret().to_owned())
        .unwrap_or_default()
}

#[derive(Default)]
pub(super) struct FakePasswords {
    pub stored: Option<String>,
    pub reads: Mutex<usize>,
    pub writes: Mutex<Vec<String>>,
    pub fail_write: bool,
}

#[async_trait]
impl UserPasswords for FakePasswords {
    async fn stored_password(&self, _user_id: &str) -> Result<Option<String>, UiSessionError> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        *reads = reads.saturating_add(1);
        drop(reads);
        Ok(self.stored.clone())
    }

    async fn write_password(&self, _user_id: &str, hash: &str) -> Result<(), UiSessionError> {
        if self.fail_write {
            return Err(injected("user write"));
        }
        self.writes.lock().unwrap().push(hash.to_owned());
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeRows {
    pub rows: Vec<LiteLLMVerificationToken>,
    pub found: Option<LiteLLMVerificationToken>,
    pub deleted: Mutex<Vec<String>>,
    pub fail_read: bool,
    pub fail_delete: bool,
}

#[async_trait]
impl UiSessionRows for FakeRows {
    async fn sessions_for_user(
        &self,
        _user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError> {
        if self.fail_read {
            return Err(injected("session read"));
        }
        Ok(self.rows.clone())
    }

    async fn find_session(
        &self,
        _hashed_token: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError> {
        Ok(self.found.clone())
    }

    async fn delete_sessions(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        log_tokens(
            &self.deleted,
            self.fail_delete,
            "session delete",
            hashed_tokens,
        )
    }
}

#[derive(Default)]
pub(super) struct FakeArchive {
    pub archived: Mutex<Vec<Vec<String>>>,
    pub changed_by: Mutex<Vec<Option<String>>>,
    pub fail: bool,
}

#[async_trait]
impl SessionArchive for FakeArchive {
    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), UiSessionError> {
        let tokens = rows.iter().map(token_of).collect();
        self.archived.lock().unwrap().push(tokens);
        self.changed_by
            .lock()
            .unwrap()
            .push(litellm_changed_by.map(str::to_owned));
        if self.fail {
            return Err(injected("archive"));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeEviction {
    pub evicted: Mutex<Vec<String>>,
    pub fail: bool,
}

#[async_trait]
impl SessionEviction for FakeEviction {
    async fn evict(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        log_tokens(&self.evicted, self.fail, "cache eviction", hashed_tokens)
    }
}

pub(super) struct FakeHasher {
    pub verify: bool,
    pub hashed: Mutex<Vec<String>>,
}

impl Default for FakeHasher {
    fn default() -> Self {
        Self {
            verify: true,
            hashed: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl PasswordHashing for FakeHasher {
    async fn hash_password(&self, password: &SecretString) -> Result<String, UiSessionError> {
        let text = format!("scrypt:test:{}", password.expose_secret());
        self.hashed.lock().unwrap().push(text.clone());
        Ok(text)
    }

    async fn verify_password(&self, _password: &SecretString, _stored: &str) -> bool {
        self.verify
    }
}

#[derive(Default)]
pub(super) struct FakeBreach {
    pub breached: bool,
    pub checked: Mutex<Vec<String>>,
}

#[async_trait]
impl BreachScreening for FakeBreach {
    async fn validate_password_not_breached(
        &self,
        password: &SecretString,
    ) -> Result<(), PasswordError> {
        self.checked
            .lock()
            .unwrap()
            .push(password.expose_secret().to_owned());
        if self.breached {
            return Err(PasswordError::Breached);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(super) struct AuditRecord {
    pub object_id: String,
    pub action: AuditAction,
    pub litellm_changed_by: Option<String>,
    pub caller: CallerIdentity,
    pub litellm_proxy_admin_name: Option<String>,
    pub table_name: AuditTable,
    pub before_value: Option<String>,
    pub after_value: Option<String>,
}

#[derive(Default)]
pub(super) struct RecordingAudit {
    pub entries: Mutex<Vec<AuditRecord>>,
}

#[async_trait]
impl UiSessionAudit for RecordingAudit {
    async fn create_object_audit_log(&self, entry: ObjectAuditLog<'_>) {
        self.entries.lock().unwrap().push(AuditRecord {
            object_id: entry.object_id.to_owned(),
            action: entry.action,
            litellm_changed_by: entry.litellm_changed_by.map(str::to_owned),
            caller: entry.caller.clone(),
            litellm_proxy_admin_name: entry.litellm_proxy_admin_name.map(str::to_owned),
            table_name: entry.table_name,
            before_value: entry.before_value.map(str::to_owned),
            after_value: entry.after_value.map(str::to_owned),
        });
    }
}

fn log_tokens(
    target: &Mutex<Vec<String>>,
    fail: bool,
    stage: &str,
    hashed_tokens: &[String],
) -> Result<(), UiSessionError> {
    target
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend_from_slice(hashed_tokens);
    if fail {
        return Err(injected(stage));
    }
    Ok(())
}

fn injected(stage: &str) -> UiSessionError {
    UiSessionError::from(StoreError::without_source(stage))
}
