#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_guardrails::mcp_jwt_signer::JwtSigner;
use betterlite_guardrails::mcp_jwt_signer::jwks_document::get_jwks;
use betterlite_guardrails::mcp_jwt_signer::signer_settings::SignerOptions;
use betterlite_mcp::gateway_dcr::single_use::{
    ClaimAuthority, ClaimOutcome, PeekOutcome, SingleUseGuard,
};
use betterlite_mcp::gateway_token::support::SessionEntropy as _;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_mcp::mcp::oauth_root::JwtSigner as _;

use super::{OsEntropy, SlotSigner, claim_authority};
use crate::proxy_logging::v3_limiter::tests::support::redis_cache;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::standalone_cache;

const CODE_KEY: &str = "mcp_gateway_code:first";
const TTL_SECONDS: i64 = 60;

#[tokio::test]
async fn without_redis_the_guard_is_local_and_a_second_claim_is_replayed() {
    let authority = claim_authority(None);
    assert!(matches!(authority, ClaimAuthority::Local(_)));
    let guard = SingleUseGuard::from(authority);
    assert_eq!(guard.peek(CODE_KEY).await, PeekOutcome::Unclaimed);
    assert_eq!(
        guard.claim(CODE_KEY, TTL_SECONDS).await,
        ClaimOutcome::First
    );
    assert_eq!(
        guard.claim(CODE_KEY, TTL_SECONDS).await,
        ClaimOutcome::Replayed
    );
    assert_eq!(guard.peek(CODE_KEY).await, PeekOutcome::Claimed);
    assert_eq!(
        guard.claim("mcp_gateway_code:second", TTL_SECONDS).await,
        ClaimOutcome::First
    );
}

#[tokio::test]
async fn with_a_redis_client_the_guard_is_shared_and_fails_closed_on_a_fault() {
    let (redis, _refused) = standalone_cache().await;
    let authority = claim_authority(Some(&redis));
    let ClaimAuthority::Shared(claims) = &authority else {
        panic!("a Redis client makes the shared authority");
    };
    assert!(Arc::ptr_eq(&claims.redis, &redis));
    let guard = SingleUseGuard::from(authority);
    assert_eq!(
        guard.claim(CODE_KEY, TTL_SECONDS).await,
        ClaimOutcome::Unavailable
    );
    assert_eq!(guard.peek(CODE_KEY).await, PeekOutcome::Unavailable);
}

#[tokio::test]
async fn the_signer_reads_the_shared_slot_on_every_call() {
    let state = state_for(&empty_config());
    let signer = SlotSigner {
        slot: Arc::clone(&state.shared.jwt_signer),
    };
    assert_eq!(signer.jwks(), None);
    assert_eq!(signer.jwks_max_age(), 0);
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let active = Arc::new(
        JwtSigner::new(
            &SignerOptions::default(),
            &environment,
            state.shared.http.client.clone(),
        )
        .unwrap(),
    );
    state.shared.jwt_signer.set(Arc::clone(&active));
    assert_eq!(signer.jwks(), Some(get_jwks(&active.key)));
    assert_eq!(signer.jwks_max_age(), 300);
}

#[test]
fn session_entropy_draws_fresh_bytes_each_time() {
    let first = OsEntropy.jti().unwrap();
    let second = OsEntropy.jti().unwrap();
    assert_ne!(first, second);
    assert_ne!(first, [0_u8; 16]);
}

#[tokio::test]
async fn shared_peek_distinguishes_a_missing_key_from_a_claim_without_consuming_it() {
    let fixture = RedisFixture::start().await.unwrap();
    let redis = redis_cache(&fixture).await;
    let guard = SingleUseGuard::from(claim_authority(Some(&redis)));
    assert_eq!(guard.peek(CODE_KEY).await, PeekOutcome::Unclaimed);
    assert_eq!(
        guard.claim(CODE_KEY, TTL_SECONDS).await,
        ClaimOutcome::First
    );
    assert_eq!(guard.peek(CODE_KEY).await, PeekOutcome::Claimed);
    assert_eq!(guard.peek(CODE_KEY).await, PeekOutcome::Claimed);
}
