use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_mcp::bridge_credentials::{BridgeKeyError, envelope_keys_from_master_key};
use betterlite_mcp::envelope::EnvelopeKeys;
use betterlite_mcp::session_credentials::{
    SessionSigningConfigError, resolve_session_signing_keys,
};
use betterlite_mcp::types::SessionSigningKeys;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

// As in LiteLLM's lru_cache(maxsize=8), each master-key KDF runs once per key, not per request
#[derive(Default)]
pub struct DerivedKeys {
    envelope: Mutex<Option<Cached<EnvelopeKeys>>>,
    session: Mutex<Option<Cached<SessionSigningKeys>>>,
}

struct Cached<K> {
    master_key: SecretString,
    keys: Arc<K>,
}

// A derivation failure, including the blocking task that carried it
#[derive(Debug, thiserror::Error)]
pub enum DerivedKeyError {
    #[error("{0}")]
    Envelope(#[from] BridgeKeyError),
    #[error("{0}")]
    Session(#[from] SessionSigningConfigError),
    #[error("the key derivation task failed: {0}")]
    Task(#[source] tokio::task::JoinError),
    #[error("the key derivation task was lost")]
    Lost,
}

impl DerivedKeys {
    // The envelope signing and encryption keys, derived off the async worker on a cold slot
    pub async fn envelope(
        &self,
        master_key: &SecretString,
    ) -> Result<Arc<EnvelopeKeys>, DerivedKeyError> {
        if let Some(keys) = cached(&self.envelope, master_key) {
            return Ok(keys);
        }
        let key = master_key.clone();
        let derived = derive_in_blocking(move || envelope_keys_from_master_key(&key)).await?;
        let keys = Arc::new(derived?);
        store(&self.envelope, master_key, &keys);
        Ok(keys)
    }

    // Only the scrypt-derived default is cached, as in LiteLLM; a configured RS256 key re-resolves
    pub async fn session(
        &self,
        master_key: &SecretString,
        signing: &SigningConfig,
    ) -> Result<Arc<SessionSigningKeys>, DerivedKeyError> {
        if !matches!(signing, SigningConfig::Absent) {
            return derive_session(master_key, signing).await;
        }
        if let Some(keys) = cached(&self.session, master_key) {
            return Ok(keys);
        }
        let keys = derive_session(master_key, signing).await?;
        store(&self.session, master_key, &keys);
        Ok(keys)
    }
}

// Resolve both the default and the configured session keys on the blocking pool
async fn derive_session(
    master_key: &SecretString,
    signing: &SigningConfig,
) -> Result<Arc<SessionSigningKeys>, DerivedKeyError> {
    let key = master_key.clone();
    let signing = signing.clone();
    let derived = derive_in_blocking(move || resolve_session_signing_keys(&key, &signing)).await?;
    Ok(Arc::new(derived?))
}

fn cached<K>(slot: &Mutex<Option<Cached<K>>>, master_key: &SecretString) -> Option<Arc<K>> {
    let guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = guard.as_ref()?;
    if entry.master_key.expose_secret() != master_key.expose_secret() {
        return None;
    }
    Some(Arc::clone(&entry.keys))
}

fn store<K>(slot: &Mutex<Option<Cached<K>>>, master_key: &SecretString, keys: &Arc<K>) {
    let entry = Cached {
        master_key: master_key.clone(),
        keys: Arc::clone(keys),
    };
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some(entry);
}

async fn derive_in_blocking<D, T>(derive: D) -> Result<T, DerivedKeyError>
where
    D: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(derive);
    match tasks.join_next().await {
        Some(Ok(value)) => Ok(value),
        Some(Err(error)) => Err(DerivedKeyError::Task(error)),
        None => Err(DerivedKeyError::Lost),
    }
}
