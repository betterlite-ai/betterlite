use async_trait::async_trait;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_db::database_faults::DbError;
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::JwtMappingSource;
use crate::master_database_auth::ports::MasterKeyResolver;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::pending::PendingAutoRegister;

// _raw_cache's async_get_cache and async_set_cache/async_delete_cache over the auth cache: values are the strings this module writes.
#[async_trait]
pub trait MappingCache: Send + Sync {
    async fn get(&self, key: &str) -> Option<String>;
    async fn set(&self, key: &str, value: &str, ttl: f64) -> Result<(), AuthFailure>;
    async fn delete(&self, key: &str) -> Result<(), AuthFailure>;
}

// generate_key_helper_fn's arguments that carry the validated JWT identity, with the claim it registers.
#[derive(Clone, Copy, Debug)]
pub struct NewKey<'key> {
    pub team_id: Option<&'key str>,
    pub user_id: Option<&'key str>,
    pub organization_id: Option<&'key str>,
    pub agent_id: Option<&'key str>,
    pub metadata_claim_field: &'key str,
    pub metadata_claim_value: &'key str,
}

// B893's creation service: the plaintext token of the key it persisted.
#[async_trait]
pub trait KeyCreator: Send + Sync {
    async fn create(&self, request: NewKey<'_>) -> Result<SecretString, AuthFailure>;
}

// the mapping row _auto_register_jwt_mapping inserts.
#[derive(Clone, Copy, Debug)]
pub struct NewMapping<'mapping> {
    pub jwt_issuer: &'mapping str,
    pub jwt_claim_name: &'mapping str,
    pub jwt_claim_value: &'mapping str,
    pub token: &'mapping str,
    pub created_by: &'mapping str,
    pub updated_by: &'mapping str,
}

// LiteLLM reads str(e).lower() for "unique" or "p2002"; the message is all the race classification needs.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct MappingWriteError {
    pub message: String,
    pub database: Option<DbError>,
}

impl MappingWriteError {
    #[must_use]
    pub fn message(message: String) -> Self {
        Self {
            message,
            database: None,
        }
    }

    #[must_use]
    pub fn database(source: DbError) -> Self {
        Self {
            message: source.to_string(),
            database: Some(source),
        }
    }

    #[must_use]
    pub fn is_unique_conflict(&self) -> bool {
        let lowered = self.message.to_lowercase();
        lowered.contains("unique") || lowered.contains("p2002")
    }
}

// the mapping table writes and the orphan cleanup a failed race needs.
#[async_trait]
pub trait MappingWrite: Send + Sync {
    async fn create(&self, mapping: NewMapping<'_>) -> Result<(), MappingWriteError>;
    async fn delete_key(&self, token_hash: &str) -> Result<(), MappingWriteError>;
}

// the typed litellm_jwtauth values and the collaborators _resolve_jwt_to_virtual_key reads.
pub struct LookupDependencies<'deps> {
    pub settings: &'deps Settings,
    pub source: Option<&'deps dyn JwtMappingSource>,
    pub cache: &'deps dyn MappingCache,
    pub identity: &'deps dyn MasterKeyResolver,
}

// the team/user/org/end-user/agent IDs JWTAuthManager.auth_builder validated before auto-registration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegistrationIdentity {
    pub team_id: Option<String>,
    pub user_id: Option<String>,
    pub org_id: Option<String>,
    pub end_user_id: Option<String>,
    pub agent_id: Option<String>,
}

// what _auto_register_jwt_mapping writes besides the pending claim.
pub struct AutoRegisterDependencies<'deps> {
    pub settings: &'deps Settings,
    pub source: Option<&'deps dyn JwtMappingSource>,
    pub cache: &'deps dyn MappingCache,
    pub identity: &'deps dyn MasterKeyResolver,
    pub keys: &'deps dyn KeyCreator,
    pub mappings: &'deps dyn MappingWrite,
}

// the three answers the caller distinguishes: a mapped key, the pending registration, or team-auth fallback.
#[derive(Clone, Debug)]
pub enum Resolution {
    Key(Box<UserAPIKeyAuth>),
    Pending(Box<PendingAutoRegister>),
    Fallback,
}
