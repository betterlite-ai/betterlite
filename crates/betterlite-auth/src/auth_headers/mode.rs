use betterlite_config::sections::auth_headers::Settings;
use betterlite_config::sections::auth_user_lookup::RbacRole;
use betterlite_config::sections::jwt_settings::records::RoutingOverride;

use crate::auxiliary_routes::INFO_ROUTES;
use crate::dev_auth_mode::{AuthModeFlags, AuthModeSwitch};
use crate::jwt_oauth_routing::should_route_jwt_to_oauth2_override;
use crate::resolved_key::credential::is_jwt;
use crate::route_match::classifier::is_llm_api_route;
use crate::route_match::templates::RouteValue;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectedValidator {
    Key,
    Jwt,
    Oauth2,
    Oauth2Proxy,
}

// The config section reads the three switches as booleans; betterlite-config cannot name betterlite-auth's flags.
#[must_use]
pub const fn flags(settings: &Settings) -> AuthModeFlags {
    AuthModeFlags {
        enable_jwt_auth: AuthModeSwitch(settings.enable_jwt_auth),
        enable_oauth2_auth: AuthModeSwitch(settings.enable_oauth2_auth),
        enable_oauth2_proxy_auth: AuthModeSwitch(settings.enable_oauth2_proxy_auth),
    }
}

// backend_dispatch's selection: OAuth2 for a global switch or a matched routing override on LLM and info routes,
// then the OAuth2 proxy, then JWT for a token that looks like one, then the virtual key path.
// Unverified claims only pick a validator; the selected validator still authenticates.
#[must_use]
pub fn select_mode(
    token: &str,
    route: &str,
    flags: AuthModeFlags,
    routing_overrides: Option<&[RoutingOverride]>,
) -> SelectedValidator {
    let is_info_route = INFO_ROUTES.contains(&route);
    let is_llm_route = is_llm_api_route(&RouteValue::Text(route));
    let jwt_token = flags.enable_jwt_auth.0 && is_jwt(Some(token));
    let route_jwt_to_oauth2 =
        jwt_token && should_route_jwt_to_oauth2_override(token, routing_overrides);
    let override_oauth2 = route_jwt_to_oauth2 && (is_llm_route || is_info_route);
    let global_oauth2 = flags.enable_oauth2_auth.0 && (is_llm_route || is_info_route);
    if (global_oauth2 && !jwt_token) || override_oauth2 {
        return SelectedValidator::Oauth2;
    }
    if flags.enable_oauth2_proxy_auth.0 {
        return SelectedValidator::Oauth2Proxy;
    }
    if jwt_token {
        return SelectedValidator::Jwt;
    }
    SelectedValidator::Key
}

// get_rbac_role: an admin scope on the token makes a proxy admin and every other scope set a team user.
#[must_use]
pub fn rbac_role(admin_jwt_scope: &str, scopes: &[String]) -> RbacRole {
    if scopes.iter().any(|scope| scope == admin_jwt_scope) {
        return RbacRole::ProxyAdmin;
    }
    RbacRole::Team
}
