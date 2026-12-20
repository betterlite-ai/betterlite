#![cfg(test)]
#![allow(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "each test states one LiteLLM behavior and asserts it end to end"
)]

mod admin;
mod errors;
mod keys;
mod postgres;
mod support;
mod v1;
mod v2;
