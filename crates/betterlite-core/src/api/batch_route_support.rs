#![expect(
    clippy::disallowed_types,
    reason = "the provider create port takes the request map LiteLLM spreads into acreate_batch, so the map and its values are its wire type"
)]

pub mod error;
pub mod fallback;
pub mod input;
pub mod lookup;
pub mod provider;
pub mod result;
pub mod runner;
pub mod service;
pub mod tags;

mod tests;
