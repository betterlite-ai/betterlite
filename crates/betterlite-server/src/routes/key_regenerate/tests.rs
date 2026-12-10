#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn regenerate_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    let shared = Slot::invalidation(&state).expect("the slot composes");
    let shared_cache = Slot::gateway_cache(&state).expect("the slot composes");
    let collabs = super::wiring::collaborators(&state, None).expect("the regenerate route builds");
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
