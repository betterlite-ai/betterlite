#![cfg(test)]

use crate::auth::route_match::admit;

#[test]
fn production_router_refuses_the_access_group_read_paths() {
    assert_eq!(
        admit("/v1/access_group", "GET").unwrap_err().to_string(),
        "route not recognized"
    );
    assert_eq!(
        admit("/v1/unified_access_group", "GET")
            .unwrap_err()
            .to_string(),
        "route not recognized"
    );
    assert_eq!(
        admit("/v1/access_group/g1", "GET").unwrap_err().to_string(),
        "route not recognized"
    );
    assert_eq!(
        admit("/v1/unified_access_group/g1", "GET")
            .unwrap_err()
            .to_string(),
        "route not recognized"
    );
}
