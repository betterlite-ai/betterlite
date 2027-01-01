pub mod ports;
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aws_lc_rs::error::Unspecified;
use aws_lc_rs::rand::fill;
use betterlite_guardrails::mcp_jwt_signer::jwks_document::{JwksDocument, get_jwks, jwks_max_age};
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_mcp::gateway_dcr::single_use::{
    ClaimAuthority, ClaimBackend, ClaimBackendError, MemoryClaimStore, SystemClaimClock,
};
use betterlite_mcp::gateway_token::support::SessionEntropy;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_mcp::mcp::oauth_root::JwtSigner as RootSigner;
use num_traits::ToPrimitive as _;

const CLAIM_STEP: f64 = 1.0_f64;
const JTI_BYTES: usize = 16;

// The shared single-use authority: INCR with the claim's expiry on the coordination Redis, failing closed on any fault
pub struct RedisClaims {
    pub redis: Arc<RedisCache>,
}

impl ClaimBackend for RedisClaims {
    // RedisCache logs the fault itself, and the guard's error carries no cause
    async fn increment(&self, key: &str, ttl_seconds: i64) -> Result<u64, ClaimBackendError> {
        let pending = self
            .redis
            .async_increment(key, CLAIM_STEP, Some(ttl_seconds), false);
        let count = pending.await.map_err(|_error| ClaimBackendError)?;
        count.to_u64().ok_or(ClaimBackendError)
    }

    async fn read(&self, key: &str) -> Result<Option<u64>, ClaimBackendError> {
        // A batch includes missing keys with a null reply, but omits the key on a Redis fault.
        let stored = self
            .redis
            .async_batch_get_cache(&[Some(key)])
            .await
            .map_err(|_error| ClaimBackendError)?
            .remove(key)
            .ok_or(ClaimBackendError)?;
        // peek reads presence only: LiteLLM counts any stored value but None as claimed, so a value that is not a count reads as one claim
        Ok(match stored {
            None | Some(CachedValue::Null) => None,
            Some(CachedValue::Number(count)) => Some(count.as_u64().unwrap_or(1_u64)),
            Some(
                CachedValue::Object(_)
                | CachedValue::Boolean(_)
                | CachedValue::Text(_)
                | CachedValue::Array(_),
            ) => Some(1_u64),
        })
    }
}

// LiteLLM resolves redis_usage_cache on every claim; the coordination Redis is fixed at startup, so the choice is made once
#[must_use]
pub fn claim_authority(usage: Option<&Arc<RedisCache>>) -> ClaimAuthority<RedisClaims> {
    usage.map_or_else(
        || {
            ClaimAuthority::Local(MemoryClaimStore {
                clock: Box::new(SystemClaimClock),
                entries: Mutex::new(HashMap::new()),
            })
        },
        |redis| {
            ClaimAuthority::Shared(RedisClaims {
                redis: Arc::clone(redis),
            })
        },
    )
}

// openid_configuration and jwks_json call get_mcp_jwt_signer per request, so a guardrail that sets the signer after start shows up
pub struct SlotSigner {
    pub slot: Arc<JwtSignerSlot>,
}

impl RootSigner for SlotSigner {
    fn jwks(&self) -> Option<JwksDocument> {
        self.slot.get().map(|signer| get_jwks(&signer.key))
    }

    // jwks_json reads the age only after jwks found a signer; with none there is nothing to cache
    fn jwks_max_age(&self) -> u32 {
        self.slot.get().map_or(0_u32, |signer| {
            u32::try_from(jwks_max_age(&signer.key)).unwrap_or(u32::MAX)
        })
    }
}

// B4676's session token ids come from the operating system's random source
pub struct OsEntropy;

impl SessionEntropy for OsEntropy {
    fn jti(&self) -> Result<[u8; JTI_BYTES], Unspecified> {
        let mut jti = [0_u8; JTI_BYTES];
        fill(&mut jti)?;
        Ok(jti)
    }
}
