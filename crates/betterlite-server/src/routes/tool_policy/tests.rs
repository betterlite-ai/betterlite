#![cfg(test)]

use crate::auth::route_match::admit;

#[test]
fn tool_write_routes_pass_the_route_match_stage() {
    admit("/v1/tool/policy", "POST").unwrap();
    admit("/v1/tool/get_weather/overrides", "DELETE").unwrap();
    admit("/v1/tool//overrides", "DELETE").unwrap();
}
