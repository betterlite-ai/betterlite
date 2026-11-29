use super::support::{open_registry, protected_registry, settings, settings_with};

use crate::jwt_db_teams::route::is_team_route_allowed;
use crate::jwt_db_teams::settings::DbTeamSettings;
use crate::pass_through_registry::PassThroughRegistry;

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
    assert_default_route_groups(&registry, &settings);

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

// the five pinned default groups admit their routes, and nothing outside them
fn assert_default_route_groups(registry: &PassThroughRegistry, settings: &DbTeamSettings) {
    let method = Some("POST");
    assert!(is_team_route_allowed(
        "/v1/chat/completions",
        method,
        registry,
        settings
    ));
    assert!(is_team_route_allowed(
        "/key/info",
        method,
        registry,
        settings
    ));
    assert!(is_team_route_allowed(
        "/mcp/tools",
        method,
        registry,
        settings
    ));
    assert!(is_team_route_allowed(
        "/v1/messages",
        method,
        registry,
        settings
    ));
    assert!(is_team_route_allowed(
        "/v1/messages/count_tokens",
        method,
        registry,
        settings
    ));
    assert!(!is_team_route_allowed(
        "/key/generate",
        method,
        registry,
        settings
    ));
}
