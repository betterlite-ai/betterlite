use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::MatchedPath;
use axum::http::{Request, header};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::auth_route_policy::admission::{RoutePolicyInput, is_api_route_allowed};
use betterlite_auth::auth_route_policy::mask::mask_user_id;
use betterlite_auth::auxiliary_routes::INFO_ROUTES;
use betterlite_auth::management_routes::ORG_ADMIN_ONLY_ROUTES;
use betterlite_auth::organization_route_policy::team_context::PATCH_TEAM_ROUTE_TEMPLATE;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::classifier::is_llm_api_route;
use betterlite_auth::route_match::templates::RouteValue;
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;

use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::request_body_safety::request_object;
use crate::auth::route_match::decoded_route_path;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

mod tests;

// the shared policy words the admin-only refusal its own way; LiteLLM answers with this sentence after its authentication wrapper adds the prefix (route_checks.py L246-L256, auth_exception_handler.py L75-L80)
const ADMIN_ONLY_DENIAL: &str = "Only a proxy admin can call ";
const LITELLM_ADMIN_ONLY: &str = "Authentication Error, Only proxy admin can be used to generate, delete, update info for new keys/users/teams";
const UNKNOWN_IDENTITY: &str = "unknown";

// the key the auth service authenticated and its owner's live row; without one the master key leaves the stage without a policy
#[derive(Clone, Debug, Default)]
pub struct AuthRoutePolicyRule {
    pub token: Option<UserAPIKeyAuth>,
    pub user: Option<LiteLLMUserTable>,
}

#[derive(Clone, Debug)]
pub struct RoutePolicyStageInput {
    pub context: AuthContext,
    pub token: Option<UserAPIKeyAuth>,
    pub user: Option<LiteLLMUserTable>,
    pub route: String,
    pub route_template: Option<String>,
    pub method: Option<String>,
    pub user_id_query: Option<String>,
    pub body: JsonObject,
    pub admin_only_routes: Vec<String>,
    pub team_allowed_routes: Vec<String>,
    pub registry: PassThroughRegistry,
}

pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let rule = request
        .extensions()
        .get::<Arc<AuthRoutePolicyRule>>()
        .cloned()
        .unwrap_or_default();
    let (admin_only_routes, team_allowed_routes, registry) = server_routes(request);
    let route = request_route(request);
    // the inference and info branches answer before the policy reads a body, so only the rest pay for parsing it
    let reads_body =
        !is_llm_api_route(&RouteValue::Text(&route)) && !INFO_ROUTES.contains(&route.as_str());
    let parsed = if reads_body {
        request_body(request, body)
    } else {
        JsonObject::new()
    };
    let stage = RoutePolicyStageInput {
        context,
        token: rule.token.clone(),
        user: rule.user.clone(),
        route,
        route_template: request
            .extensions()
            .get::<MatchedPath>()
            .map(|matched| matched.as_str().to_owned()),
        method: Some(request.method().as_str().to_uppercase()),
        user_id_query: query_user_id(request.uri().query()),
        body: parsed,
        admin_only_routes,
        team_allowed_routes,
        registry,
    };
    Ok(StageInput::AuthRoutePolicy(Box::new(stage)))
}

// RouteChecks.non_proxy_admin_allowed_routes_check once the auth chain resolved the caller's key and row
pub(crate) fn run_stage(stage: &RoutePolicyStageInput) -> Result<AuthContext, StageFailure> {
    let token = stage
        .context
        .principal
        .source_key
        .0
        .as_ref()
        .or(stage.token.as_ref());
    let Some(caller) = token else {
        return Ok(stage.context.clone());
    };
    // LiteLLM forces a PROXY_ADMIN user row from the token when the store has none, so the record's own role stands in for it here (user_api_key_auth.py L3010-L3015).
    if stage.user.is_none() && stage.context.principal.roles.contains(&Role::PlatformAdmin) {
        return Ok(stage.context.clone());
    }
    // auth_checks.py L1249-L1270 runs the organization check before _is_api_route_allowed on these routes
    if ORG_ADMIN_ONLY_ROUTES.contains(&stage.route.as_str()) {
        return Ok(stage.context.clone());
    }
    // LiteLLM judges the route on the body add_team_org_context fills and the membership row the common checks fetched, so the PATCH template is theirs (auth_checks.py L1263-L1275)
    if stage.route_template.as_deref() == Some(PATCH_TEAM_ROUTE_TEMPLATE) {
        return Ok(stage.context.clone());
    }
    // the auth chain read the owner row and stamped its role on the key, so that role and the key's user id stand in for the row the stage does not carry (user_api_key_auth.py L2267-L2299, auth_checks.py L1305-L1310)
    let own_row = token_user_row(caller);
    let input = RoutePolicyInput {
        route: &stage.route,
        method: stage.method.as_deref(),
        user_id_query: stage.user_id_query.as_deref(),
        body: &stage.body,
        token: Some(caller),
        user: stage.user.as_ref().or(own_row.as_ref()),
        registry: &stage.registry,
        admin_only_routes: &stage.admin_only_routes,
        team_allowed_routes: &stage.team_allowed_routes,
    };
    is_api_route_allowed(&input).map_err(|exception| {
        StageFailure::AuthRoutePolicy(admin_only_message(exception, caller, &stage.route))
    })?;
    Ok(stage.context.clone())
}

// the owner row's route-relevant fields as the auth chain read them: the user id the key names and the role that row held (user_api_key_auth.py L2267-L2299)
fn token_user_row(caller: &UserAPIKeyAuth) -> Option<LiteLLMUserTable> {
    let identity = key_identity(caller);
    let user_id = identity.user_id.filter(|id| !id.is_empty())?;
    let role = identity.user_role?;
    Some(LiteLLMUserTable {
        user_id,
        user_alias: None,
        team_id: None,
        sso_user_id: None,
        organization_id: None,
        object_permission_id: None,
        password: None,
        password_reset_required: None,
        last_breach_check_at: None,
        teams: Vec::new(),
        user_role: Some(role.to_string()),
        max_budget: None,
        spend: Decimal::ZERO,
        user_email: None,
        models: Vec::new(),
        metadata: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: Vec::new(),
        policies: Vec::new(),
        model_spend: OptionalPayload::default(),
        model_max_budget: OptionalPayload::default(),
        created_at: None,
        updated_at: None,
        organization_memberships: None,
        object_permission: None,
    })
}

// the key's own role and user_id, masked the way LiteLLM masks them, complete its admin-only sentence; every other denial keeps the policy's own message
fn admin_only_message(
    exception: Box<ProxyException>,
    caller: &UserAPIKeyAuth,
    route: &str,
) -> Box<ProxyException> {
    if !exception.message.starts_with(ADMIN_ONLY_DENIAL) {
        return exception;
    }
    let identity = key_identity(caller);
    let role = identity.user_role.map_or_else(
        || UNKNOWN_IDENTITY.to_owned(),
        |known_role| known_role.to_string(),
    );
    let user_id = identity
        .user_id
        .unwrap_or_else(|| UNKNOWN_IDENTITY.to_owned());
    let mut rewritten = exception;
    rewritten.message = format!(
        "{LITELLM_ADMIN_ONLY}. Route={route}. Your role={role}. Your user_id={}",
        mask_user_id(&user_id)
    );
    rewritten
}

// the registrations and JWT team routes the virtual-key route stage reads, and the configured admin-only list
fn server_routes(request: &Request<Body>) -> (Vec<String>, Vec<String>, PassThroughRegistry) {
    request.extensions().get::<Arc<ServerState>>().map_or_else(
        || {
            (
                Vec::new(),
                Vec::new(),
                PassThroughRegistry {
                    root_path: String::new(),
                    registrations: Vec::new(),
                },
            )
        },
        |server| {
            (
                server.auth_route_policy.admin_only_routes.clone(),
                server.virtual_key_routes.team_allowed_routes.clone(),
                server.virtual_key_routes.registry_snapshot(),
            )
        },
    )
}

// LiteLLM hands the role checks the request's parsed body, so the auth reader's object is what the policy sees
fn request_body(request: &Request<Body>, body: Option<&Bytes>) -> JsonObject {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let Some(bytes) = body else {
        return JsonObject::new();
    };
    request_object(bytes, content_type).unwrap_or_default()
}

// Starlette's query_params.get: the last value of a repeated name wins
fn query_user_id(query: Option<&str>) -> Option<String> {
    let mut user_id = None;
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if name == "user_id" {
            user_id = Some(value.into_owned());
        }
    }
    user_id
}

// get_request_route over the dispatched path, decoded as uvicorn decodes the request line
fn request_route(request: &Request<Body>) -> String {
    let raw = request.uri().path();
    let decoded = decoded_route_path(raw);
    let path = decoded.as_deref().unwrap_or(raw);
    get_request_route(&RequestRouteSource {
        scope: Ok(Some(ScopeFields {
            path: Some(path),
            app_root_path: None,
            root_path: None,
        })),
        url_path: path,
    })
}
