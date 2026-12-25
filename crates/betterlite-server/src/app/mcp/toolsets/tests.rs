#![cfg(test)]

use rstest::rstest;

use crate::auth::route_match::admit;

// the route gate answers 404 for a path no area admits, before any toolset handler runs
#[rstest]
#[case::create("POST", "/v1/mcp/toolset")]
#[case::list("GET", "/v1/mcp/toolset")]
#[case::update("PUT", "/v1/mcp/toolset")]
#[case::detail("GET", "/v1/mcp/toolset/toolset-1")]
#[case::remove("DELETE", "/v1/mcp/toolset/toolset-1")]
fn the_route_gate_admits_every_toolset_path(#[case] method: &str, #[case] route: &str) {
    admit(route, method).unwrap();
}
