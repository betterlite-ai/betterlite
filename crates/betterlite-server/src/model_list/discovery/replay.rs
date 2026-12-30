use std::collections::VecDeque;
use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_model_lists::wildcard::WildcardError;
use futures_util::future::BoxFuture;
use secrecy::ExposeSecret as _;

use super::fetch::{Fetch, ListingError};
use super::{Batch, Execution, Listing};

// Bound queue entries separately because even a failed row needs an ordered slot.
pub(super) const MAX_OCCURRENCES: usize = 0x4000;
pub(super) const MAX_REPLAY_BYTES: usize = 64 * 1024 * 1024;

impl Batch {
    pub(in crate::model_list) const fn check_limits(&self) -> Result<(), WildcardError> {
        if self.occurrences > MAX_OCCURRENCES || self.bytes > MAX_REPLAY_BYTES {
            return Err(WildcardError::Lookup);
        }
        Ok(())
    }

    pub(super) fn share(&mut self, models: Vec<String>) -> Result<Arc<[String]>, WildcardError> {
        if let Some(answer) = self.shared.get(models.as_slice()) {
            return Ok(Arc::clone(answer));
        }
        let bytes = models
            .iter()
            .fold(size_of_val(models.as_slice()), |total, name| {
                total.saturating_add(name.capacity())
            });
        self.bytes = self.bytes.saturating_add(bytes);
        self.check_limits()?;
        let answer = Arc::<[String]>::from(models);
        self.shared.insert(Arc::clone(&answer));
        Ok(answer)
    }

    fn enqueue(&mut self, key: String, fetch: Fetch) {
        let params = &fetch.cache_params;
        self.bytes = self
            .bytes
            .saturating_add(params.model.capacity())
            .saturating_add(params.api_base.as_ref().map_or(0, String::capacity))
            .saturating_add(params.api_version.as_ref().map_or(0, String::capacity))
            .saturating_add(
                fetch
                    .api_key
                    .as_ref()
                    .map_or(0, |secret| secret.expose_secret().len()),
            );
        if self.check_limits().is_ok() {
            self.pending.push((key, fetch));
        }
    }
}

impl Listing<'_> {
    pub(super) fn record(&self, key: String, fetch: Fetch) -> Result<Vec<String>, ListingError> {
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let answer =
            if let Some(previous) = batch.replay.get_mut(&key).and_then(VecDeque::pop_front) {
                previous
            } else {
                batch.occurrences = batch.occurrences.saturating_add(1);
                // Enumeration swallows endpoint errors, so resolve checks the request limits before returning any names.
                if batch.check_limits().is_err() {
                    return Ok(Vec::new());
                }
                // Once a row must wait, later cache entries may expire before their turn.
                let cached = if batch.pending.is_empty() {
                    self.catalog.lookup(fetch.provider, &fetch.cache_params)?
                } else {
                    None
                };
                let Some(models) = cached else {
                    batch.enqueue(key, fetch);
                    return Ok(Vec::new());
                };
                let Ok(shared) = batch.share(models) else {
                    return Ok(Vec::new());
                };
                shared
            };
        let models = answer.to_vec();
        batch.answers.entry(key).or_default().push_back(answer);
        Ok(models)
    }

    // Inference can add wildcards, and the agent's ceiling can itself require provider discovery.
    pub(crate) fn expand<'call, F, Fut, E>(
        &'call self,
        execution: Execution,
        collect: F,
    ) -> BoxFuture<'call, Result<Vec<String>, E>>
    where
        F: Fn() -> Fut + Send + Sync + 'call,
        Fut: Future<Output = Result<Vec<String>, E>> + Send + 'call,
        E: From<WildcardError>,
    {
        Box::pin(async move {
            let mut names = collect().await?;
            while self.resolve(execution).await? {
                names = collect().await?;
            }
            Ok(names)
        })
    }

    pub(crate) async fn resolve(&self, execution: Execution) -> Result<bool, WildcardError> {
        let pending = {
            let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
            batch.check_limits()?;
            mem::take(&mut batch.pending)
        };
        if pending.is_empty() {
            return Ok(false);
        }
        for (key, fetch) in pending {
            // Only successful responses populate the cache, so a failed row leaves its successor free to retry.
            let models = match self.catalog.lookup(fetch.provider, &fetch.cache_params) {
                Ok(Some(cached)) => cached,
                Ok(None) => execution.run(self.catalog, &key, fetch).await?,
                Err(error) => {
                    ListingError::Cache(error).warn(fetch.provider);
                    Vec::new()
                }
            };
            let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
            let answer = batch.share(models)?;
            batch.answers.entry(key).or_default().push_back(answer);
        }
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        batch.replay = mem::take(&mut batch.answers);
        Ok(true)
    }
}
