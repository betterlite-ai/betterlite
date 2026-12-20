use std::collections::BTreeMap;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::controls::multipart::DEFAULT_MAX_RECURSE_DEPTH;
use betterlite_secret_managers::secret_lookup::ports::OidcTokenCache;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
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
    let slot = acquired.map_err(|_closed| OverlayError::WorkerUnavailable)?;
    let (sender, answer) = oneshot::channel();
    let thread = thread::Builder::new()
        .name("config-overlay-worker".to_owned())
        .spawn(move || drop((slot, sender.send(work()))))
        .map_err(|source| OverlayError::WorkerStart { source })?;
    workers.track(thread);
    let outcome = answer.await;
    outcome.map_err(|_closed| OverlayError::WorkerUnavailable)
}

pub(crate) trait ReferenceVisitor {
    type Error;

    fn visit_reference(&mut self, value: &mut JsonValue) -> Result<(), Self::Error>;
}

// _check_for_os_environ_vars: a mapping past the depth limit keeps its references
pub(crate) fn walk_entries<'value, Values, Visitor>(
    visitor: &mut Visitor,
    values: Values,
    depth: usize,
) -> Result<(), Visitor::Error>
where
    Values: IntoIterator<Item = &'value mut JsonValue>,
    Visitor: ReferenceVisitor,
{
    if depth > DEFAULT_MAX_RECURSE_DEPTH {
        tracing::warn!(
            "Maximum recursion depth ({DEFAULT_MAX_RECURSE_DEPTH}) reached while processing config."
        );
        return Ok(());
    }
    for value in values {
        walk_value(visitor, value, depth)?;
    }
    Ok(())
}

// _resolved_config_value: mappings recurse, mappings inside lists recurse, and other list items stay as written
fn walk_value<Visitor>(
    visitor: &mut Visitor,
    value: &mut JsonValue,
    depth: usize,
) -> Result<(), Visitor::Error>
where
    Visitor: ReferenceVisitor,
{
    if value
        .as_str()
        .is_some_and(|text| text.starts_with(ENVIRONMENT_PREFIX))
    {
        return visitor.visit_reference(value);
    }
    let nested = depth.saturating_add(1);
    match value {
        JsonValue::Object(fields) => walk_entries(visitor, fields.values_mut(), nested),
        JsonValue::Array(items) => {
            for fields in items.iter_mut().filter_map(JsonValue::as_object_mut) {
                walk_entries(visitor, fields.values_mut(), nested)?;
            }
            Ok(())
        }
        JsonValue::String(_) | JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {
            Ok(())
        }
    }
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
        let mut visitor = self;
        walk_entries(&mut visitor, values, depth)
    }
}

impl ReferenceVisitor for &Resolver<'_> {
    type Error = OverlayError;

    // a missing value becomes null
    fn visit_reference(&mut self, value: &mut JsonValue) -> Result<(), OverlayError> {
        let Some(text) = value.as_str() else {
            return Ok(());
        };
        let secret = self.lookup.get_secret(self.env, text, None)?;
        *value = match secret {
            Some(SecretValue::Text(resolved)) => {
                JsonValue::String(resolved.expose_secret().to_owned())
            }
            Some(SecretValue::Bool(flag)) => JsonValue::Bool(flag),
            None => JsonValue::Null,
        };
        Ok(())
    }
}

struct ReferenceNames(Vec<String>);

impl ReferenceVisitor for ReferenceNames {
    type Error = OverlayError;

    fn visit_reference(&mut self, value: &mut JsonValue) -> Result<(), OverlayError> {
        if let Some(name) = value
            .as_str()
            .and_then(|text| text.strip_prefix(ENVIRONMENT_PREFIX))
        {
            self.0.push(name.to_owned());
        }
        Ok(())
    }
}

pub(crate) fn collect_references(config: &mut ConfigMap) -> Vec<String> {
    let mut names = ReferenceNames(Vec::new());
    walk_entries(&mut names, config.values_mut(), 0).unwrap_or_default();
    names.0
}

pub(crate) fn restore_oidc_tokens(lookup: &SecretLookup, fetched: OidcTokenCache) {
    let mut cache = lookup
        .oidc_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache.extend(fetched.into_inner().unwrap_or_else(PoisonError::into_inner));
}
