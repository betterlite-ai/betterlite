use async_trait::async_trait;
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::ports::Dependencies as ValidationDependencies;
use crate::resolved_key::auth::UserAPIKeyAuth;

// B870: IdentityStore.resolve followed by key_from_principal, with its ProxyException handed on unchanged
#[async_trait]
pub trait MasterKeyResolver: Send + Sync {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure>;
}

// B734's _cache_key_object, scheduled on the loop rather than awaited by this stage
pub trait MasterKeyCacheSink: Send + Sync {
    fn schedule(&self, hashed_token: String, token: &UserAPIKeyAuth);
}

// the loaded master credential, which a typed config rejects before this stage unless state was injected
pub enum ConfiguredMaster {
    Text(SecretString),
    NonString(String),
}

// the credential the request presented: a string, a nonstring value, or nothing at all
pub enum PresentedCredential {
    Text(SecretString),
    NonString(String),
    Missing,
}

impl PresentedCredential {
    #[must_use]
    pub const fn text(&self) -> Option<&SecretString> {
        match self {
            Self::Text(key) => Some(key),
            Self::NonString(_) | Self::Missing => None,
        }
    }
}

// the identity store, the key cache and the validated-key service this stage composes
pub struct MasterDatabaseDependencies<'deps> {
    pub master_key: &'deps ConfiguredMaster,
    pub enable_jwt_auth: bool,
    pub resolver: &'deps dyn MasterKeyResolver,
    pub cache: &'deps dyn MasterKeyCacheSink,
    pub validation: &'deps ValidationDependencies<'deps>,
}
