use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use betterlite_models::decisions::Json;
use tokio::time::timeout;

use super::cache::{VALIDATION_KEY_PREFIX, ValidationCache, Verdict};
use super::existence::{EndUserExistence, UserExistence, UserProbe};
use crate::auth_cache::AuthCacheError;

// the two existence probes an unknown id can match, end users first
pub struct DatabaseLookups {
    pub end_users: Arc<dyn EndUserExistence>,
    pub users: Arc<dyn UserExistence>,
    pub deadline_seconds: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ResolveRequest<'request> {
    pub raw_end_user_id: Option<&'request str>,
    pub key_end_user_budget_id: Option<&'request str>,
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("the end-user validation cache could not be read")]
    CacheRead(#[source] AuthCacheError),
    #[error("the end-user validation verdict could not be cached")]
    CacheWrite(#[source] AuthCacheError),
}

// LiteLLM's resolve_and_validate_end_user_id over the configured flag, the lookups and the raw cache
pub struct EndUserIdResolver {
    pub validate_end_user_id_in_db: bool,
    pub max_end_user_budget_id: Option<String>,
    pub lookups: Option<DatabaseLookups>,
    pub cache: Arc<dyn ValidationCache>,
}

// the wired ports stay out of the log: only which probes exist is readable
impl fmt::Debug for EndUserIdResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndUserIdResolver")
            .field(
                "validate_end_user_id_in_db",
                &self.validate_end_user_id_in_db,
            )
            .field("max_end_user_budget_id", &self.max_end_user_budget_id)
            .field("lookups", &self.lookups.is_some())
            .finish_non_exhaustive()
    }
}

impl EndUserIdResolver {
    pub async fn resolve(
        &self,
        request: &ResolveRequest<'_>,
    ) -> Result<Option<String>, ResolveError> {
        let Some(raw_end_user_id) = request.raw_end_user_id else {
            return Ok(None);
        };
        if !self.validate_end_user_id_in_db {
            return Ok(Some(raw_end_user_id.to_owned()));
        }
        let Some(lookups) = &self.lookups else {
            return Ok(Some(raw_end_user_id.to_owned()));
        };
        let has_default_budget = self.has_default_budget(request);
        let cache_key = format!("{VALIDATION_KEY_PREFIX}{raw_end_user_id}");
        if let Some(verdict) = self.cached_verdict(&cache_key).await? {
            return Ok(match verdict {
                Verdict::Valid => Some(raw_end_user_id.to_owned()),
                Verdict::Invalid => has_default_budget.then(|| raw_end_user_id.to_owned()),
            });
        }
        let is_valid = lookups.validate(raw_end_user_id).await;
        self.cache_verdict(&cache_key, is_valid).await?;
        Ok((is_valid || has_default_budget).then(|| raw_end_user_id.to_owned()))
    }

    // Python's bool(): an empty proxy default is unset, while any key value, even "", was supplied
    fn has_default_budget(&self, request: &ResolveRequest<'_>) -> bool {
        self.max_end_user_budget_id
            .as_deref()
            .is_some_and(|budget_id| !budget_id.is_empty())
            || request.key_end_user_budget_id.is_some()
    }

    async fn cached_verdict(&self, cache_key: &str) -> Result<Option<Verdict>, ResolveError> {
        let cached = self
            .cache
            .read(cache_key)
            .await
            .map_err(ResolveError::CacheRead)?;
        Ok(cached.as_ref().and_then(Verdict::of_cached))
    }

    async fn cache_verdict(&self, cache_key: &str, is_valid: bool) -> Result<(), ResolveError> {
        let verdict = if is_valid {
            Verdict::Valid
        } else {
            Verdict::Invalid
        };
        self.cache
            .write(
                cache_key,
                &Json::Text(verdict.text().to_owned()),
                verdict.ttl(),
            )
            .await
            .map_err(ResolveError::CacheWrite)
    }
}

impl DatabaseLookups {
    async fn validate(&self, end_user_id: &str) -> bool {
        let probe = exists_in_db(self.end_users.as_ref(), self.users.as_ref(), end_user_id);
        let deadline = if self.deadline_seconds <= 0.0_f64 {
            Duration::ZERO
        } else if let Ok(duration) = Duration::try_from_secs_f64(self.deadline_seconds) {
            duration
        } else {
            return probe.await;
        };
        timeout(deadline, probe).await.unwrap_or_else(|_elapsed| {
            tracing::debug!(
                deadline_seconds = self.deadline_seconds,
                "end_user validation: existence probe exceeded its deadline"
            );
            false
        })
    }
}

// either lookup answering a row validates the id; a failure only logs and falls through
pub async fn exists_in_db(
    end_users: &dyn EndUserExistence,
    users: &dyn UserExistence,
    end_user_id: &str,
) -> bool {
    let end_user_found = match end_users.end_user_exists(end_user_id).await {
        Ok(found) => found,
        Err(error) => {
            tracing::debug!("end_user validation: get_end_user_object lookup failed: {error}");
            false
        }
    };
    if end_user_found {
        return true;
    }
    let probe = UserProbe {
        user_id: end_user_id,
        user_email: end_user_id.contains('@').then_some(end_user_id),
        user_id_upsert: false,
        check_db_only: false,
    };
    match users.user_exists(&probe).await {
        Ok(found) => found,
        Err(error) => {
            tracing::debug!("end_user validation: get_user_object lookup failed: {error}");
            false
        }
    }
}
