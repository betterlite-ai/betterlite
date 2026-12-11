#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[tokio::test]
async fn regenerate_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let composition = Slot::composed(&state.auth_key_lookup).expect("the slot composes");
    let shared = Arc::clone(&composition.invalidation);
    let shared_cache = Arc::clone(&composition.cache);
    let collabs = super::wiring::collaborators(&state, None);
    let invalidation = collabs
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
    let cache = collabs
        .cache
        .as_ref()
        .expect("the route reads the shared cache");
    assert!(Arc::ptr_eq(cache, &shared_cache));
}
