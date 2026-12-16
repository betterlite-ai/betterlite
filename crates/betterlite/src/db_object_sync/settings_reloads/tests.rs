#![cfg(test)]

#[path = "tests/alerts/tests.rs"]
mod alerts;
#[path = "tests/lookup/tests.rs"]
mod lookup;
#[path = "tests/postgres/tests.rs"]
mod postgres;
#[path = "semantic_filter/tests.rs"]
mod semantic_filter;
#[path = "tests/startup/tests.rs"]
mod startup;
#[path = "tests/support/tests.rs"]
mod support;
#[path = "tests/units/tests.rs"]
mod units;
