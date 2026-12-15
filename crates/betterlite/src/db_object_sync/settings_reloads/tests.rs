#![cfg(test)]

#[path = "tests/postgres/tests.rs"]
mod postgres;
#[path = "semantic_filter/tests.rs"]
mod semantic_filter;
#[path = "tests/support/tests.rs"]
mod support;
#[path = "tests/units/tests.rs"]
mod units;
