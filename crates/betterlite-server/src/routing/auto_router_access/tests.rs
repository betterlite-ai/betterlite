#![cfg(test)]

use betterlite_server_inference::auto_router_access::fixtures::scenario::input::{
    FailureInput, Scenario,
};
use betterlite_server_inference::auto_router_access::fixtures::scenario::outcome::Outcome;
use betterlite_server_inference::auto_router_access::fixtures::scenario::run::run_scenario;

// the same table runs in betterlite-server-inference, the package that owns the mutants, so one source
// keeps the task's named checks in betterlite-server and the mutation coverage in the owning crate
#[path = "../../../../betterlite-server-inference/src/auto_router_access/tests/tables.rs"]
mod tables;
