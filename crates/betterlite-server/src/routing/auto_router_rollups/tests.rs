#![cfg(test)]

use betterlite_server_inference::auto_router_rollups::{
    Admission, LoggedTurn, RollupError, flush, latest,
};

#[path = "../../../../betterlite-server-inference/src/auto_router_rollups/tests.rs"]
mod cases;
