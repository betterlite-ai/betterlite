use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_db::mcp_stored_contracts::JsonValue;
use chrono::{DateTime, Duration, Utc};
use thiserror::Error;

use super::{IdentityClock, JsonGet, JsonGetError, MCPOAuthIdentityBinding};

mod tests;

const JWKS_CACHE_TTL_SECONDS: i64 = 3600;
const JWKS_CACHE_ENTRIES: usize = 200;
const DISCOVERY_SUFFIX: &str = "/.well-known/openid-configuration";

#[derive(Debug, Error)]
pub enum JwksError {
    #[error(transparent)]
    Fetch(JsonGetError),
    #[error("OIDC discovery at {discovery_url} returned no jwks_uri")]
    Discovery { discovery_url: String },
    #[error("JWKS document at {url} has no 'keys' array")]
    NoKeys { url: String },
}

// LiteLLM's _jwks_cache, owned by this value: a URL-keyed map with a fixed 3600 second lifetime and InMemoryCache's 200 entry cap.
pub struct IssuerJwks<J: JsonGet> {
    json: J,
    clock: IdentityClock,
    cached: Mutex<BTreeMap<String, CachedKeys>>,
}

struct CachedKeys {
    keys: Vec<JsonValue>,
    expires_at: DateTime<Utc>,
}

impl<J: JsonGet> IssuerJwks<J> {
    #[must_use]
    pub const fn new(json: J, clock: IdentityClock) -> Self {
        Self {
            json,
            clock,
            cached: Mutex::new(BTreeMap::new()),
        }
    }

    // LiteLLM's _fetch_issuer_jwks: the configured URL, else discovery, then the document under its URL for an hour.
    pub async fn issuer_keys(
        &self,
        binding: &MCPOAuthIdentityBinding,
    ) -> Result<Vec<JsonValue>, JwksError> {
        let url = self.jwks_url(binding).await?;
        if let Some(keys) = self.cached_keys(&url) {
            return Ok(keys);
        }
        let document = self.json.get_json(&url).await.map_err(JwksError::Fetch)?;
        let keys = keys_from_document(&document, &url)?;
        self.store(&url, &keys);
        Ok(keys)
    }

    async fn jwks_url(&self, binding: &MCPOAuthIdentityBinding) -> Result<String, JwksError> {
        if let Some(url) = binding.jwks_url.as_deref().filter(|url| !url.is_empty()) {
            return Ok(url.to_owned());
        }
        let discovery_url = format!("{}{DISCOVERY_SUFFIX}", binding.issuer.trim_end_matches('/'));
        let metadata = self
            .json
            .get_json(&discovery_url)
            .await
            .map_err(JwksError::Fetch)?;
        let JsonValue::Object(fields) = metadata else {
            return Err(JwksError::Discovery { discovery_url });
        };
        match fields.get("jwks_uri") {
            Some(JsonValue::String(url)) if !url.is_empty() => Ok(url.clone()),
            Some(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_)
                | JsonValue::String(_),
            )
            | None => Err(JwksError::Discovery { discovery_url }),
        }
    }

    fn cached_keys(&self, url: &str) -> Option<Vec<JsonValue>> {
        let now = (self.clock)();
        let mut cache = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = cache.get(url) else {
            return None;
        };
        let live = entry.expires_at >= now;
        let keys = entry.keys.clone();
        if !live {
            drop(cache.remove(url));
        }
        drop(cache);
        live.then_some(keys)
    }

    // LiteLLM's InMemoryCache.set: drop the expired entries, keep at most 200 by evicting the earliest expiry, then insert.
    fn store(&self, url: &str, keys: &[JsonValue]) {
        let now = (self.clock)();
        let Some(expires_at) = now.checked_add_signed(Duration::seconds(JWKS_CACHE_TTL_SECONDS))
        else {
            return;
        };
        let mut cache = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|_, entry| entry.expires_at >= now);
        while cache.len() >= JWKS_CACHE_ENTRIES {
            let Some(expiring) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            drop(cache.remove(&expiring));
        }
        drop(cache.insert(
            url.to_owned(),
            CachedKeys {
                keys: keys.to_vec(),
                expires_at,
            },
        ));
    }
}

// LiteLLM's check on the JWKS answer: an object with a "keys" array, cached only when it passes.
pub fn keys_from_document(document: &JsonValue, url: &str) -> Result<Vec<JsonValue>, JwksError> {
    let JsonValue::Object(fields) = document else {
        return Err(JwksError::NoKeys {
            url: url.to_owned(),
        });
    };
    match fields.get("keys") {
        Some(JsonValue::Array(keys)) => Ok(keys.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Object(_),
        )
        | None => Err(JwksError::NoKeys {
            url: url.to_owned(),
        }),
    }
}
