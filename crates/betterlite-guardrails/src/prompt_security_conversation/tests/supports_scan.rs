#![cfg(test)]

use super::support::guard;
use crate::guardrail_base::contract::GuardrailContract as _;

#[test]
fn tracks_tool_filter() {
    let mut built = guard();
    assert!(!built.supports_tool_result_scan());
    built.check_tool_results = true;
    assert!(built.supports_tool_result_scan());
}
