use super::support::{open_registry, protected_registry, settings, settings_with};

use crate::jwt_db_teams::route::is_team_route_allowed;

#[test]
fn passthrough_method_uppercase() {
    let registry = protected_registry("/custom/passthrough", "POST");
    let settings = settings_with(false, &[]);
    assert!(is_team_route_allowed(
        "/custom/passthrough",
        Some("post"),
        &registry,
        &settings
    ));
    assert!(is_team_route_allowed(
        "/custom/passthrough",
        Some("POST"),
        &registry,
        &settings
    ));
    assert!(!is_team_route_allowed(
        "/custom/passthrough",
        Some("get"),
        &registry,
        &settings
    ));
    // the route is outside the configured groups, so only the passthrough exemption admits it
    assert!(!is_team_route_allowed(
        "/custom/passthrough",
        Some("POST"),
        &open_registry(),
        &settings
    ));
}

#[test]
fn team_route_group_defaults() {
    let registry = open_registry();
    let settings = settings();
    for route in [
        "/v1/chat/completions",
        "/key/info",
        "/mcp/tools",
        "/v1/messages",
        "/v1/messages/count_tokens",
    ] {
        assert!(
            is_team_route_allowed(route, Some("POST"), &registry, &settings),
            "{route} is in the default team groups"
        );
    }
    assert!(!is_team_route_allowed(
        "/key/generate",
        Some("POST"),
        &registry,
        &settings
    ));

    let custom = settings_with(false, &["/key/generate"]);
    assert!(is_team_route_allowed(
        "/key/generate",
        Some("POST"),
        &registry,
        &custom
    ));
    assert!(!is_team_route_allowed(
        "/v1/chat/completions",
        Some("POST"),
        &registry,
        &custom
    ));
}
