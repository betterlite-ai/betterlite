#![cfg(test)]

use std::sync::Arc;

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

use super::build;

#[test]
fn member_delete_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    let shared = Slot::invalidation(&state).expect("the slot composes");
    let engine = build(&state);
    let invalidation = engine
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}
