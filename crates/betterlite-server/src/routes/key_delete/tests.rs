#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[tokio::test]
async fn delete_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let built = super::deps::build(&state);
    let invalidation = built
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}
