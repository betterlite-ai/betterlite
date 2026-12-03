use std::sync::Arc;

use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_mcp::bridge_credentials::{BridgeKeyError, envelope_keys_from_master_key};
use betterlite_mcp::envelope::EnvelopeKeys;
use betterlite_mcp::session_credentials::{
    SessionSigningConfigError, resolve_session_signing_keys,
};
use betterlite_mcp::types::SessionSigningKeys;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

// As in LiteLLM's lru_cache(maxsize=8), each master-key KDF runs once per settings generation
#[derive(Default)]
pub struct DerivedKeys {
    envelope: Slot<EnvelopeKeys>,
    session: Slot<SessionSigningKeys>,
    configured_session: Slot<SessionSigningKeys>,
}

impl DerivedKeys {
    // The envelope signing and encryption keys, one coalesced KDF per master key
    pub async fn envelope(
        &self,
        master_key: &SecretString,
    ) -> Result<Arc<EnvelopeKeys>, DerivedKeyError> {
        self.envelope
            .derived(master_key, |key| {
                envelope_keys_from_master_key(key).map_err(DerivedKeyError::from)
            })
            .await
    }

    // Only the scrypt default is cached, as in LiteLLM; a configured RS256 key re-resolves
    pub async fn session(
        &self,
        master_key: &SecretString,
        signing: &SigningConfig,
    ) -> Result<Arc<SessionSigningKeys>, DerivedKeyError> {
        if matches!(signing, SigningConfig::Absent) {
            return self
                .session
                .derived(master_key, |key| {
                    resolve_session_signing_keys(key, &SigningConfig::Absent)
                        .map_err(DerivedKeyError::from)
                })
                .await;
        }
        let configured = signing.clone();
        self.configured_session
            .once(master_key, move |key| {
                resolve_session_signing_keys(key, &configured).map_err(DerivedKeyError::from)
            })
            .await
    }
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

struct Cached<K> {
    master_key: SecretString,
    keys: Arc<K>,
}

// The derivation's master key travels back with its outcome, so a waiter knows what it collected
type Derived<K> = (SecretString, Result<K, DerivedKeyError>);

// The KDFs one key kind owns, so a cancelled request leaves its work and its result behind
pub(crate) struct Slot<K> {
    state: Mutex<SlotState<K>>,
}

struct SlotState<K> {
    ready: Option<Cached<K>>,
    tasks: JoinSet<Derived<K>>,
}

impl<K> Default for SlotState<K> {
    fn default() -> Self {
        Self {
            ready: None,
            tasks: JoinSet::new(),
        }
    }
}

impl<K> Default for Slot<K> {
    fn default() -> Self {
        Self {
            state: Mutex::new(SlotState::default()),
        }
    }
}

impl<K: Send + 'static> Slot<K> {
    // A second caller, cancelled or not, joins the first: at most one KDF per slot at a time
    pub(crate) async fn derived<D>(
        &self,
        master_key: &SecretString,
        derive: D,
    ) -> Result<Arc<K>, DerivedKeyError>
    where
        D: FnOnce(&SecretString) -> Result<K, DerivedKeyError> + Send + 'static,
    {
        let mut state = self.state.lock().await;
        if let Some(keys) = Self::drain(&mut state, master_key).await? {
            return Ok(keys);
        }
        let (key, outcome) = collect_job(&mut state, master_key, derive).await?;
        let keys = Arc::new(outcome?);
        state.ready = Some(Cached {
            master_key: key,
            keys: Arc::clone(&keys),
        });
        Ok(keys)
    }

    // A configured signing key is not cached, as in LiteLLM, but its job outlives its request
    pub(crate) async fn once(
        &self,
        master_key: &SecretString,
        derive: impl FnOnce(&SecretString) -> Result<K, DerivedKeyError> + Send + 'static,
    ) -> Result<Arc<K>, DerivedKeyError> {
        let mut state = self.state.lock().await;
        let (_key, outcome) = collect_job(&mut state, master_key, derive).await?;
        outcome.map(Arc::new)
    }

    // Collect jobs an earlier caller left in the slot until the cache answers or no work remains
    async fn drain(
        state: &mut SlotState<K>,
        master_key: &SecretString,
    ) -> Result<Option<Arc<K>>, DerivedKeyError> {
        loop {
            if let Some(cached) = state.ready.as_ref()
                && master_keys_match(&cached.master_key, master_key)
            {
                return Ok(Some(Arc::clone(&cached.keys)));
            }
            if state.tasks.is_empty() {
                return Ok(None);
            }
            match state.tasks.join_next().await {
                Some(Ok((key, Ok(keys)))) => {
                    state.ready = Some(Cached {
                        master_key: key,
                        keys: Arc::new(keys),
                    });
                }
                Some(Ok((job_key, Err(error)))) => {
                    if master_keys_match(&job_key, master_key) {
                        return Err(error);
                    }
                }
                Some(Err(error)) => return Err(DerivedKeyError::Task(error)),
                None => return Ok(None),
            }
        }
    }
}

// The next settled job, spawning the caller's when the slot has none in flight
async fn collect_job<K, D>(
    state: &mut SlotState<K>,
    master_key: &SecretString,
    derive: D,
) -> Result<Derived<K>, DerivedKeyError>
where
    K: Send + 'static,
    D: FnOnce(&SecretString) -> Result<K, DerivedKeyError> + Send + 'static,
{
    if state.tasks.is_empty() {
        spawn_derivation(state, master_key, derive);
    }
    match state.tasks.join_next().await {
        Some(Ok(job)) => Ok(job),
        Some(Err(error)) => Err(DerivedKeyError::Task(error)),
        None => Err(DerivedKeyError::Lost),
    }
}

fn spawn_derivation<K, D>(state: &mut SlotState<K>, master_key: &SecretString, derive: D)
where
    K: Send + 'static,
    D: FnOnce(&SecretString) -> Result<K, DerivedKeyError> + Send + 'static,
{
    let key = master_key.clone();
    state.tasks.spawn_blocking(move || {
        let outcome = derive(&key);
        (key, outcome)
    });
}

// A constant-time compare, so a shared prefix never shows through a longer compare time
fn master_keys_match(stored: &SecretString, presented: &SecretString) -> bool {
    bool::from(
        stored
            .expose_secret()
            .as_bytes()
            .ct_eq(presented.expose_secret().as_bytes()),
    )
}
