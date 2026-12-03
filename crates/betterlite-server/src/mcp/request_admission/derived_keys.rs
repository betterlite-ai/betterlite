use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_mcp::bridge_credentials::{BridgeKeyError, envelope_keys_from_master_key};
use betterlite_mcp::envelope::EnvelopeKeys;
use betterlite_mcp::session_credentials::{
    SessionSigningConfigError, resolve_session_signing_keys,
};
use betterlite_mcp::types::SessionSigningKeys;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;
use tokio::sync::{Mutex, watch};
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
            .derived(
                master_key,
                |key| envelope_keys_from_master_key(key).map_err(DerivedKeyError::from),
                true,
            )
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
                .derived(
                    master_key,
                    |key| {
                        resolve_session_signing_keys(key, &SigningConfig::Absent)
                            .map_err(DerivedKeyError::from)
                    },
                    true,
                )
                .await;
        }
        let configured = signing.clone();
        self.configured_session
            .derived(
                master_key,
                move |key| {
                    resolve_session_signing_keys(key, &configured).map_err(DerivedKeyError::from)
                },
                false,
            )
            .await
    }

    // Close every slot and await the KDFs still running, including one a cancelled request left
    pub async fn shutdown(&self) {
        self.envelope.shutdown().await;
        self.session.shutdown().await;
        self.configured_session.shutdown().await;
    }
}

// A derivation failure, or a slot that has closed and refuses new work
#[derive(Debug, thiserror::Error)]
pub enum DerivedKeyError {
    #[error("{0}")]
    Envelope(#[from] BridgeKeyError),
    #[error("{0}")]
    Session(#[from] SessionSigningConfigError),
    #[error("the key derivation task panicked")]
    Panicked,
    #[error("the key derivation task was lost")]
    Lost,
    #[error("the key derivation cache is shut down")]
    Shutdown,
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
    // the job publishes here before it signals, so a waiter that subscribed late still finds it
    outcomes: Arc<StdMutex<Vec<Derived<K>>>>,
    in_flight: Arc<AtomicBool>,
    completed: watch::Sender<u64>,
}

struct SlotState<K> {
    ready: Option<Cached<K>>,
    tasks: JoinSet<()>,
    closed: bool,
}

impl<K> Default for Slot<K> {
    fn default() -> Self {
        Self {
            state: Mutex::new(SlotState {
                ready: None,
                tasks: JoinSet::new(),
                closed: false,
            }),
            outcomes: Arc::default(),
            in_flight: Arc::default(),
            completed: watch::Sender::new(0),
        }
    }
}

impl<K: Send + Sync + 'static> Slot<K> {
    // A second caller, cancelled or not, joins the first: at most one KDF per slot at a time, and
    // `cache` keeps the collected outcome for the next caller
    pub(crate) async fn derived<D>(
        &self,
        master_key: &SecretString,
        derive: D,
        cache: bool,
    ) -> Result<Arc<K>, DerivedKeyError>
    where
        D: Fn(&SecretString) -> Result<K, DerivedKeyError> + Send + Sync + 'static,
    {
        let shared_derive = Arc::new(derive);
        let mut state = self.state.lock().await;
        let mut completed = self.completed.subscribe();
        loop {
            while state.tasks.try_join_next().is_some() {}
            if cache && let Some(keys) = cached_for(&state, master_key) {
                return Ok(keys);
            }
            if let Some(outcome) = take_matching(&self.outcomes, master_key) {
                return finish_outcome(&mut state, master_key, outcome, cache);
            }
            if state.closed {
                return Err(DerivedKeyError::Shutdown);
            }
            if let Some(outcome) = self.begin_job(&mut state, master_key, &shared_derive) {
                return finish_outcome(&mut state, master_key, outcome, cache);
            }
            drop(state);
            completed
                .changed()
                .await
                .map_err(|_dropped| DerivedKeyError::Lost)?;
            state = self.state.lock().await;
        }
    }

    // Start the slot's KDF unless one runs, and hand back an outcome that raced the check
    fn begin_job<D>(
        &self,
        state: &mut SlotState<K>,
        master_key: &SecretString,
        shared_derive: &Arc<D>,
    ) -> Option<Result<K, DerivedKeyError>>
    where
        D: Fn(&SecretString) -> Result<K, DerivedKeyError> + Send + Sync + 'static,
    {
        if self.in_flight.load(Ordering::SeqCst) {
            return None;
        }
        // a job that cleared the flag had already published, so this look sees its outcome
        if let Some(outcome) = take_matching(&self.outcomes, master_key) {
            return Some(outcome);
        }
        self.in_flight.store(true, Ordering::SeqCst);
        let key = master_key.clone();
        let outcomes = Arc::clone(&self.outcomes);
        let in_flight = Arc::clone(&self.in_flight);
        let signal = self.completed.clone();
        let job_derive = Arc::clone(shared_derive);
        state.tasks.spawn_blocking(move || {
            run_job(job_derive, key, &outcomes, &in_flight, &signal);
        });
        None
    }

    // Take the running jobs out and await them, so no KDF outlives the admission that started it
    pub(crate) async fn shutdown(&self) {
        let mut tasks = {
            let mut state = self.state.lock().await;
            state.closed = true;
            mem::take(&mut state.tasks)
        };
        self.completed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        while tasks.join_next().await.is_some() {}
    }
}

// The KDF job; it publishes its outcome before it signals, so a late waiter still finds it
fn run_job<K, D>(
    derive: Arc<D>,
    key: SecretString,
    outcomes: &StdMutex<Vec<Derived<K>>>,
    in_flight: &AtomicBool,
    signal: &watch::Sender<u64>,
) where
    D: Fn(&SecretString) -> Result<K, DerivedKeyError>,
{
    let outcome = catch_unwind(AssertUnwindSafe(|| (*derive)(&key)))
        .unwrap_or_else(|_panic| Err(DerivedKeyError::Panicked));
    outcomes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((key, outcome));
    in_flight.store(false, Ordering::SeqCst);
    signal.send_modify(|generation| *generation = generation.wrapping_add(1));
}

// Keep the derivation when the slot caches, then hand it to the caller that collected it
fn finish_outcome<K>(
    state: &mut SlotState<K>,
    master_key: &SecretString,
    outcome: Result<K, DerivedKeyError>,
    cache: bool,
) -> Result<Arc<K>, DerivedKeyError>
where
    K: Send + Sync + 'static,
{
    let keys = Arc::new(outcome?);
    if cache {
        state.ready = Some(Cached {
            master_key: master_key.clone(),
            keys: Arc::clone(&keys),
        });
    }
    Ok(keys)
}

// Take the derivation this master key is waiting for and leave the other keys' outcomes be
fn take_matching<K>(
    outcomes: &StdMutex<Vec<Derived<K>>>,
    master_key: &SecretString,
) -> Option<Result<K, DerivedKeyError>> {
    let mut buffer = outcomes.lock().unwrap_or_else(PoisonError::into_inner);
    let position = buffer
        .iter()
        .position(|(key, _outcome)| master_keys_match(key, master_key))?;
    let found = buffer.remove(position);
    Some(found.1)
}

fn cached_for<K>(state: &SlotState<K>, master_key: &SecretString) -> Option<Arc<K>> {
    state
        .ready
        .as_ref()
        .filter(|cached| master_keys_match(&cached.master_key, master_key))
        .map(|cached| Arc::clone(&cached.keys))
}

// A constant-time compare, so a shared prefix never shows through a longer compare time
fn master_keys_match(stored: &SecretString, presented: &SecretString) -> bool {
    let stored_bytes = stored.expose_secret().as_bytes();
    let presented_bytes = presented.expose_secret().as_bytes();
    bool::from(stored_bytes.ct_eq(presented_bytes))
}
