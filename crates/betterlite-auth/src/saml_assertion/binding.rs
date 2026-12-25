use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, MemoryMaxSize};
use subtle::ConstantTimeEq as _;

use super::error::SamlAssertionError;
use crate::auth_cache::AuthCache;
use crate::saml_provider::cache::AUTHN_REQUEST_PREFIX;
use crate::saml_provider::verify::{VerifiedAssertion, VerifiedResponse};

pub const CONSUMED_ASSERTION_PREFIX: &str = "saml_consumed_assertion";
pub const REPLAY_DEFAULT_TTL_SECONDS: u32 = 3600;
pub const REPLAY_MAX_TTL_SECONDS: u32 = 86_400;

// the user api key cache that holds LiteLLM's AuthnRequest markers and consumed assertion counters
#[async_trait]
pub trait SamlReplayCache: Send + Sync {
    async fn has_authn_request(&self, cache_key: &str) -> bool;
    async fn consume_assertion(&self, cache_key: &str, ttl_seconds: u32) -> Option<f64>;
    fn shared(&self) -> bool;
}

pub struct BindingInput<'request> {
    pub browser_request_id: Option<&'request str>,
    pub allow_unsolicited: bool,
    pub now: i64,
}

// SAMLAuthHandler._replay_guard_ttl: the assertion's remaining validity, kept between one hour and one day
#[must_use]
pub fn replay_guard_ttl(not_on_or_after: Option<i64>, now: i64) -> u32 {
    let Some(deadline) = not_on_or_after else {
        return REPLAY_DEFAULT_TTL_SECONDS;
    };
    let remaining = deadline.saturating_sub(now).clamp(
        i64::from(REPLAY_DEFAULT_TTL_SECONDS),
        i64::from(REPLAY_MAX_TTL_SECONDS),
    );
    u32::try_from(remaining).unwrap_or(REPLAY_MAX_TTL_SECONDS)
}

// SAMLAuthHandler._response_in_response_to: the Response's own id first, then a bearer SubjectConfirmationData's
#[must_use]
pub fn response_in_response_to(response: &VerifiedResponse) -> Option<&str> {
    response
        .in_response_to
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            response
                .assertions
                .iter()
                .find_map(|assertion| assertion.in_response_to.as_deref())
        })
}

// SAMLAuthHandler._enforce_response_binding; the AuthnRequest marker stays, so only the assertion counter stops a replay
pub async fn enforce_response_binding<'response, Cache>(
    response: &'response VerifiedResponse,
    cache: &Cache,
    input: &BindingInput<'_>,
) -> Result<&'response VerifiedAssertion, SamlAssertionError>
where
    Cache: SamlReplayCache + ?Sized,
{
    if let Some(in_response_to) = response_in_response_to(response) {
        let authn_key = format!("{AUTHN_REQUEST_PREFIX}:{in_response_to}");
        if !cache.has_authn_request(&authn_key).await {
            return Err(SamlAssertionError::UnknownRequest);
        }
        let bound = input
            .browser_request_id
            .is_some_and(|browser| bool::from(browser.as_bytes().ct_eq(in_response_to.as_bytes())));
        if !bound {
            return Err(SamlAssertionError::NotBound);
        }
    } else {
        unsolicited(cache, input)?;
    }
    consume(response, cache, input.now).await
}

fn unsolicited<Cache>(cache: &Cache, input: &BindingInput<'_>) -> Result<(), SamlAssertionError>
where
    Cache: SamlReplayCache + ?Sized,
{
    if input.browser_request_id.is_some() {
        return Err(SamlAssertionError::NotBound);
    }
    if !input.allow_unsolicited {
        return Err(SamlAssertionError::UnsolicitedDisabled);
    }
    if !cache.shared() {
        return Err(SamlAssertionError::UnsolicitedWithoutRedis);
    }
    Ok(())
}

async fn consume<'response, Cache>(
    response: &'response VerifiedResponse,
    cache: &Cache,
    now: i64,
) -> Result<&'response VerifiedAssertion, SamlAssertionError>
where
    Cache: SamlReplayCache + ?Sized,
{
    let assertion = response
        .assertions
        .first()
        .ok_or(SamlAssertionError::MissingAssertionId)?;
    let assertion_id = assertion
        .assertion_id
        .as_deref()
        .ok_or(SamlAssertionError::MissingAssertionId)?;
    let consumed_key = format!("{CONSUMED_ASSERTION_PREFIX}:{assertion_id}");
    let ttl = replay_guard_ttl(assertion.not_on_or_after, now);
    let count = cache.consume_assertion(&consumed_key, ttl).await;
    // a cache that answers no count lets the assertion through, as LiteLLM's does
    if count.is_some_and(|consumed| consumed > 1.0_f64) {
        return Err(SamlAssertionError::Replayed);
    }
    Ok(assertion)
}

#[async_trait]
impl<Cache> SamlReplayCache for Arc<Cache>
where
    Cache: SamlReplayCache + ?Sized,
{
    async fn has_authn_request(&self, cache_key: &str) -> bool {
        self.as_ref().has_authn_request(cache_key).await
    }

    async fn consume_assertion(&self, cache_key: &str, ttl_seconds: u32) -> Option<f64> {
        self.as_ref()
            .consume_assertion(cache_key, ttl_seconds)
            .await
    }

    fn shared(&self) -> bool {
        self.as_ref().shared()
    }
}

// LiteLLM's DualCache get_cache and async_increment_cache, with the shared Redis the auth cache may carry
#[async_trait]
impl<Memory> SamlReplayCache for AuthCache<DualCache<Memory>>
where
    Memory: MemoryCacheOps + MemoryMaxSize + 'static,
{
    async fn has_authn_request(&self, cache_key: &str) -> bool {
        self.async_get(cache_key, false).await.is_some()
    }

    async fn consume_assertion(&self, cache_key: &str, ttl_seconds: u32) -> Option<f64> {
        let options = CacheOptions {
            ttl: Some(f64::from(ttl_seconds)),
            local_only: false,
            refresh_ttl: false,
        };
        self.tier(cache_key)
            .async_increment_cache(cache_key, 1.0_f64, options)
            .await
    }

    fn shared(&self) -> bool {
        self.ordinary.redis().is_some()
    }
}
