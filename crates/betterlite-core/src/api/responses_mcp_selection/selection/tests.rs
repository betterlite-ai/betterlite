#![cfg(test)]

use std::collections::BTreeMap;

use super::{JsonBudget, ResponsesMcpSelectionError};

// only the byte cap is a size error; a payload serde cannot encode stays a payload error
#[test]
fn a_serialization_failure_is_not_a_size_error() {
    let mut budget = JsonBudget {
        written: 0,
        limit: 1,
    };
    let failure = budget.encode(&BTreeMap::from([((), 0_u32)])).unwrap_err();
    assert!(matches!(
        failure,
        ResponsesMcpSelectionError::ToolPayload(_)
    ));
}
