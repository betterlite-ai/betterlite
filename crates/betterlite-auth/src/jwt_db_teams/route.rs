use crate::auth_route_policy::jwt::allowed_routes_check;
use crate::pass_through_registry::PassThroughRegistry;
use crate::user_roles::UserRole;
use crate::virtual_key_routes::pass_through::is_protected_pass_through;

use super::settings::DbTeamSettings;

// _is_team_route_allowed: an auth-enforced passthrough is exempt, every other route reads the TEAM route groups.
#[must_use]
pub fn is_team_route_allowed(
    route: &str,
    request_method: Option<&str>,
    registry: &PassThroughRegistry,
    settings: &DbTeamSettings,
) -> bool {
    let method = request_method.map(str::to_uppercase);
    is_protected_pass_through(route, method.as_deref(), registry)
        || allowed_routes_check(
            UserRole::Team,
            route,
            &[],
            Some(&settings.team_allowed_routes),
        )
}
