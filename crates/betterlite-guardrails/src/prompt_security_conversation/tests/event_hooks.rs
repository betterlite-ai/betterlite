#![cfg(test)]

use super::support::guard;
use crate::guardrail_base::contract::GuardrailContract as _;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks::{
    DuringCall, PostCall, PreCall,
};

#[test]
fn three_events_in_order() {
    assert_eq!(
        guard().get_supported_event_hooks(),
        Some(vec![PreCall, DuringCall, PostCall])
    );
}
