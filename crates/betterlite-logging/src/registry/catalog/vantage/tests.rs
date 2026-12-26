#![cfg(test)]

use crate::registry::catalog::tests::assert_named_base_logger;

#[test]
fn vantage_resolves_to_a_do_nothing_logger_named_after_it() {
    assert_named_base_logger("vantage");
}
