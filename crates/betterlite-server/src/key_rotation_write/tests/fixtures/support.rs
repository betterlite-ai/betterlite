use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_config::sections::key_rotation_write::Settings as KeyRotationSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use serde::Serialize;
use serde_json::json;

use crate::audit_events::identity::CallerIdentity;
use crate::key_delegation::caller::Caller;
use crate::key_events::types::KeyEventCaller;
use crate::key_fields::decode::TypedValue;
use crate::key_fields::regenerate::RegenerateKeyRequest;
use crate::key_fields::response::GenerateKeyResponse;
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::error::{RotationError, TokenError};
use crate::key_rotation_write::service::{
    Regeneration, Rotation, RotationSettings, RotationTime, execute_regeneration,
};
use crate::key_rotation_write::token::{CustomKeyPolicy, RandomSource};

use super::recorder::Recorder;

pub const OLD_KEY: &str = "sk-old-key-0123456789abcdef";
pub const CHANGED_BY: &str = "admin@example.com";

#[must_use]
pub fn old_hash() -> String {
    hash_token(OLD_KEY)
}

#[must_use]
pub fn request<T>(fields: T) -> RegenerateKeyRequest
where
    T: Serialize,
{
    let value = serde_json::to_value(fields).expect("the request serializes");
    let json = serde_json::from_value::<JsonData>(value).expect("the request JSON is typed");
    RegenerateKeyRequest::read(&TypedValue { json }).expect("the regenerate request parses")
}

fn existing_row() -> LiteLLMVerificationToken {
    serde_json::from_value(json!({
        "token": old_hash(),
        "key_name": "sk-...cdef",
        "key_alias": "primary",
        "user_id": "user-1",
        "team_id": "team-1",
        "org_id": "org-1",
        "metadata": {"tier": "gold"},
        "access_group_ids": ["group-1"],
        "object_permission_id": "perm-old",
    }))
    .expect("the stored key row parses")
}

// one request's worth of context, with every knob a test may need to move
pub struct Run {
    pub existing: LiteLLMVerificationToken,
    pub data: Option<RegenerateKeyRequest>,
    pub key: String,
    pub hashed_key: String,
    pub caller: Caller,
    pub event_caller: KeyEventCaller,
    pub identity: CallerIdentity,
    pub changed_by: Option<String>,
    pub config: KeyRotationSettings,
    pub upperbounds: Option<UpperboundKeyGenerateParams>,
    pub reset: BudgetResetSettings,
    pub database: TimeZoneDatabase,
    pub now: DateTime<Utc>,
}

impl Default for Run {
    fn default() -> Self {
        Self {
            existing: existing_row(),
            data: None,
            key: String::from(OLD_KEY),
            hashed_key: old_hash(),
            caller: Caller {
                role: Some(UserRole::ProxyAdmin),
                is_session_token: false,
                is_ui_session_team_key: false,
            },
            event_caller: KeyEventCaller::default(),
            identity: CallerIdentity {
                user_id: Some(String::from("admin")),
                api_key: None,
                metadata: None,
                team_metadata: None,
            },
            changed_by: Some(String::from(CHANGED_BY)),
            config: KeyRotationSettings::default(),
            upperbounds: None,
            reset: BudgetResetSettings::default(),
            database: TimeZoneDatabase::from_env(),
            now: DateTime::parse_from_rfc3339("2026-05-06T07:08:09Z")
                .expect("the fixed instant parses")
                .with_timezone(&Utc),
        }
    }
}

impl Run {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_data<T>(mut self, fields: T) -> Self
    where
        T: Serialize,
    {
        self.data = Some(request(fields));
        self
    }

    #[must_use]
    pub fn with_upperbounds(mut self, params: UpperboundKeyGenerateParams) -> Self {
        self.upperbounds = Some(params);
        self
    }

    #[must_use]
    pub fn with_grace(mut self, spec: &str) -> Self {
        self.config.grace_period = spec.to_owned();
        self
    }

    #[must_use]
    pub fn with_caller_role(mut self, role: UserRole) -> Self {
        self.caller.role = Some(role);
        self
    }

    #[must_use]
    pub fn with_existing_alias(mut self, alias: Option<&str>) -> Self {
        self.existing.key_alias = alias.map(str::to_owned);
        self
    }

    pub async fn execute_with(
        &self,
        recorder: &dyn RotationEffects,
        policy: &dyn CustomKeyPolicy,
        randomness: &dyn RandomSource,
    ) -> Result<GenerateKeyResponse, RotationError> {
        let settings = RotationSettings {
            config: &self.config,
            upperbounds: self.upperbounds.as_ref(),
            policy,
            randomness,
        };
        let time = RotationTime {
            now: self.now,
            reset: &self.reset,
            timezone: Some("UTC"),
            database: &self.database,
        };
        let input = Regeneration {
            existing: &self.existing,
            key: &self.key,
            hashed_key: &self.hashed_key,
            data: self.data.as_ref(),
            caller: self.caller,
            event_caller: &self.event_caller,
            identity: &self.identity,
            changed_by: self.changed_by.as_deref(),
        };
        let rotation = Rotation {
            effects: recorder,
            settings: &settings,
            time: &time,
            input: &input,
        };
        execute_regeneration(&rotation).await
    }

    pub async fn run(&self, recorder: &Recorder) -> Result<GenerateKeyResponse, RotationError> {
        self.execute_with(
            recorder,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
    }
}

pub struct TestPolicy {
    pub allow: bool,
}

impl CustomKeyPolicy for TestPolicy {
    fn check(&self, _new_key: Option<&SecretString>) -> Result<(), TokenError> {
        if self.allow {
            return Ok(());
        }
        Err(TokenError::CustomKeyDisabled)
    }
}

pub struct FixedRandom {
    pub byte: u8,
}

impl RandomSource for FixedRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        bytes.fill(self.byte);
        Ok(())
    }
}

pub struct CountingRandom {
    pub byte: u8,
    pub filled: Arc<Mutex<usize>>,
}

impl RandomSource for CountingRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        *self.filled.lock().unwrap_or_else(PoisonError::into_inner) = bytes.len();
        bytes.fill(self.byte);
        Ok(())
    }
}
