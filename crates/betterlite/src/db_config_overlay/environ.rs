use std::collections::BTreeMap;
use std::io;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use async_trait::async_trait;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::controls::multipart::DEFAULT_MAX_RECURSE_DEPTH;
use betterlite_secret_managers::secret_lookup::ports::OidcTokenCache;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_server_ops::coord_redis_boot::{
    env_refs::CoordSecretLookup, error::CoordRedisError,
};
use secrecy::ExposeSecret as _;
use tokio::sync::{Semaphore, oneshot, watch};

use super::error::OverlayError;

pub(crate) const ENVIRONMENT_PREFIX: &str = "os.environ/";
pub const WORKER_LIMIT: usize = 4;

pub type ResolvedConfig = (ConfigMap, OidcTokenCache);

// The off-runtime threads belong to the adapter: a canceled reload leaves its thread here, the semaphore bounds the live ones, and the stored drain lets every shutdown call join them.
pub struct Workers {
    pub slots: Arc<Semaphore>,
    pub live: Mutex<Vec<JoinHandle<()>>>,
    pub drain: Mutex<Option<watch::Receiver<bool>>>,
}

impl Workers {
    fn track(&self, thread: JoinHandle<()>) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.retain(|handle| !handle.is_finished());
        live.push(thread);
    }

    // Takes the stored drain, or starts one over the threads live now
    fn take_drain(&self) -> Result<watch::Receiver<bool>, OverlayError> {
        let mut stored = self.drain.lock().unwrap_or_else(PoisonError::into_inner);
        if (*stored).as_ref().is_none_or(|done| *done.borrow()) {
            let live = take(&mut *self.live.lock().unwrap_or_else(PoisonError::into_inner));
            *stored = Some(Self::start_drain(live)?);
        }
        (*stored).clone().ok_or(OverlayError::WorkerUnavailable)
    }

    // The server drains the live threads with this: the join runs on a thread of its own, so no runtime thread is blocked, a canceled call leaves the drain stored for the next one, and a retry drains the threads tracked after it.
    pub async fn shutdown(&self) -> Result<(), OverlayError> {
        loop {
            let mut drained = self.take_drain()?;
            while !*drained.borrow() {
                let changed = drained.changed().await;
                changed.map_err(|_closed| OverlayError::WorkerUnavailable)?;
            }
            let idle = {
                let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
                live.is_empty()
            };
            if idle {
                return Ok(());
            }
        }
    }

    fn start_drain(live: Vec<JoinHandle<()>>) -> Result<watch::Receiver<bool>, OverlayError> {
        let (finished, running) = watch::channel(false);
        let _joiner = thread::Builder::new()
            .name("config-overlay-join".to_owned())
            .spawn(move || {
                for thread in live {
                    drop(thread.join());
                }
                let _sent = finished.send(true);
            })
            .map_err(|source| OverlayError::WorkerStart { source })?;
        Ok(running)
    }
}

// A std thread carries no runtime handle, so a manager transport takes its blocking path; a panic drops the sender, which reads as unavailable. Workers::track holds the live set's guard, so the future holds none across the await.
pub(super) async fn off_runtime<Work, Output>(
    workers: &Workers,
    work: Work,
) -> Result<Output, OverlayError>
where
    Work: FnOnce() -> Output + Send + 'static,
    Output: Send + 'static,
{
    let acquired = Arc::clone(&workers.slots).acquire_owned().await;
    let slot = acquired.map_err(|source| OverlayError::WorkersClosed { source })?;
    let (sender, answer) = oneshot::channel();
    let thread = thread::Builder::new()
        .name("config-overlay-worker".to_owned())
        .spawn(move || drop((slot, sender.send(work()))))
        .map_err(|source| OverlayError::WorkerStart { source })?;
    workers.track(thread);
    let outcome = answer.await;
    outcome.map_err(|_closed| OverlayError::WorkerUnavailable)
}

pub(crate) struct SettingsSecrets {
    pub(crate) lookup: Arc<SecretLookup>,
    pub(crate) workers: Arc<Workers>,
}

#[async_trait]
impl CoordSecretLookup for SettingsSecrets {
    async fn get_secret(
        &self,
        env: &BTreeMap<String, String>,
        name: &str,
    ) -> Result<Option<SecretValue>, CoordRedisError> {
        let lookup = Arc::clone(&self.lookup);
        let environment = env.clone();
        let key = name.to_owned();
        off_runtime(&self.workers, move || {
            SecretLookup::get_secret(&lookup, &environment, &key, None)
        })
        .await
        .map_err(lookup_error)?
        .map_err(CoordRedisError::Secrets)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("settings secret lookup failed: {source}")]
struct LookupFailure {
    #[source]
    source: OverlayError,
}

pub(super) fn lookup_error(source: OverlayError) -> CoordRedisError {
    tracing::error!(error = ?source, "settings secret worker failed");
    if matches!(source, OverlayError::WorkerUnavailable) {
        return CoordRedisError::LookupMissing;
    }
    // The Redis settings reader carries I/O failures through serde_json's error source.
    CoordRedisError::Settings {
        source: serde_json::Error::io(io::Error::other(LookupFailure { source })),
    }
}

pub(crate) enum ReferenceVisit<'state> {
    Resolve {
        lookup: &'state SecretLookup,
        env: &'state BTreeMap<String, String>,
    },
    Names(&'state mut Vec<String>),
    Substitute {
        answers: &'state BTreeMap<String, JsonValue>,
    },
}

impl ReferenceVisit<'_> {
    fn visit_reference(&mut self, value: &mut JsonValue) -> Result<(), OverlayError> {
        match self {
            Self::Resolve { lookup, env } => {
                let Some(text) = value.as_str() else {
                    return Ok(());
                };
                let secret = lookup.get_secret(env, text, None)?;
                *value = match secret {
                    Some(SecretValue::Text(resolved)) => {
                        JsonValue::String(resolved.expose_secret().to_owned())
                    }
                    Some(SecretValue::Bool(flag)) => JsonValue::Bool(flag),
                    None => JsonValue::Null,
                };
            }
            Self::Names(names) => {
                if let Some(stripped) = value
                    .as_str()
                    .and_then(|text| text.strip_prefix(ENVIRONMENT_PREFIX))
                {
                    names.push(stripped.to_owned());
                }
            }
            Self::Substitute { answers } => {
                let found = value
                    .as_str()
                    .and_then(|reference| answers.get(reference))
                    .cloned();
                if let Some(replacement) = found {
                    *value = replacement;
                }
            }
        }
        Ok(())
    }
}

// _check_for_os_environ_vars: a mapping past the depth limit keeps its references, mappings recurse, mappings inside lists recurse, and other list items stay as written
pub(crate) fn walk_entries<'value, Values>(
    visit: &mut ReferenceVisit<'_>,
    values: Values,
    depth: usize,
) -> Result<(), OverlayError>
where
    Values: IntoIterator<Item = &'value mut JsonValue>,
{
    if depth > DEFAULT_MAX_RECURSE_DEPTH {
        tracing::warn!(
            "Maximum recursion depth ({DEFAULT_MAX_RECURSE_DEPTH}) reached while processing config."
        );
        return Ok(());
    }
    for value in values {
        if value
            .as_str()
            .is_some_and(|text| text.starts_with(ENVIRONMENT_PREFIX))
        {
            visit.visit_reference(value)?;
            continue;
        }
        let nested = depth.saturating_add(1);
        match value {
            JsonValue::Object(fields) => walk_entries(visit, fields.values_mut(), nested)?,
            JsonValue::Array(items) => {
                for entry in items.iter_mut().filter_map(JsonValue::as_object_mut) {
                    walk_entries(visit, entry.values_mut(), nested)?;
                }
            }
            JsonValue::String(_) | JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
        }
    }
    Ok(())
}

pub struct Resolver<'resolve> {
    pub lookup: &'resolve SecretLookup,
    pub env: &'resolve BTreeMap<String, String>,
}

impl Resolver<'_> {
    pub fn resolve_entries<'value, Values>(
        &self,
        values: Values,
        depth: usize,
    ) -> Result<(), OverlayError>
    where
        Values: IntoIterator<Item = &'value mut JsonValue>,
    {
        let mut visit = ReferenceVisit::Resolve {
            lookup: self.lookup,
            env: self.env,
        };
        walk_entries(&mut visit, values, depth)
    }
}

pub(crate) fn collect_references(config: &mut ConfigMap) -> Vec<String> {
    let mut names = Vec::new();
    let mut visit = ReferenceVisit::Names(&mut names);
    walk_entries(&mut visit, config.values_mut(), 0).unwrap_or_default();
    names
}

pub(crate) fn restore_oidc_tokens(lookup: &SecretLookup, fetched: OidcTokenCache) {
    let mut cache = lookup
        .oidc_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache.extend(fetched.into_inner().unwrap_or_else(PoisonError::into_inner));
}
