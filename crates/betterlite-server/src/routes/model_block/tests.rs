#![cfg(test)]

use crate::auth::route_match::admit;
use rstest::rstest;

// The route-match gate answers before this router, so both paths must be in its table
#[rstest]
#[case::block("/model/block")]
#[case::unblock("/model/unblock")]
fn model_block_paths_admitted(#[case] route: &str) {
    admit(route, "POST").unwrap();
}
