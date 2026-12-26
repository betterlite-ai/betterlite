#![cfg(test)]

mod adapters;
mod receiver;
mod stream_output;
mod tenant;
mod tracing;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;

use crate::routes::tests::state_in;
use crate::state::ServerState;

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

fn variables(environment: &[(&str, &str)]) -> BTreeMap<String, String> {
    environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// the production ServerState over one config source and the environment the server started with
fn state_from(source: &str, environment: &[(&str, &str)]) -> Arc<ServerState> {
    state_in(&loaded(source), variables(environment))
}
