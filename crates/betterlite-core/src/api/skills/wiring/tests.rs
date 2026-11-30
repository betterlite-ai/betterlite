#![cfg(test)]
#![expect(
    clippy::disallowed_types,
    reason = "Request maps, tool calls and stored skill state are opaque JSON the tests build and read as the hook sees them"
)]

mod adapters;
mod lookup;
mod pre_call_gate;
mod pre_call_transform;
mod request_data;
mod support;
