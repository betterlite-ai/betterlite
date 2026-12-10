#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn delete_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    let shared = Slot::invalidation(&state).expect("the slot composes");
    let built = super::deps::build(&state).expect("the delete route builds");
    let invalidation = built
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}
