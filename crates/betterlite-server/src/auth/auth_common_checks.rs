use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::MatchedPath;
use axum::http::{Request, header};
use betterlite_auth::auth_common_checks::context::{RequestState, UserBudget};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_policy_support::extract::ToolNameExtractors;
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_config::sections::auth_common_checks::{
    Settings as CommonSettings, parse_block_unpriced,
};
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

use self::rule::{CommonChecksRule, CommonChecksStageInput};
use self::wiring::{run_checks, stage_failure, store_token};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::auth_model_patterns::max_recurse_depth_for_request;
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::auth::request_body_safety::request_object;
use crate::auth::route_match::decoded_route_path;
use crate::auth::{query_json, resolver_for};
use crate::error_body::AuthenticationFailure;
use crate::key_headers::headers_json;
use crate::state::ServerState;

pub(crate) mod ports;
pub mod rule;
mod tests;
mod wiring;

// the authentication service inserts the rule once it resolved the caller; without one the stage is inert
pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let rule = request.extensions().get::<Arc<CommonChecksRule>>().cloned();
    let state = request.extensions().get::<Arc<ServerState>>();
    let (admin_only_routes, team_allowed_routes, route_registry) = server_routes(state);
    let (database, tools) = tenant_inputs(state);
    let (settings, pricing_settings) = settings_for(state);
    let query = request.uri().query().unwrap_or_default();
    Ok(StageInput::AuthCommonChecks(Box::new(
        CommonChecksStageInput {
            context,
            rule,
            route: request_route(request),
            method: Some(request.method().as_str().to_uppercase()),
            body: request_body(request, body),
            headers: headers_json(request.headers()),
            query: query_json(Some(query)),
            trace_headers: trace_headers(request),
            path_params: BTreeSet::new(),
            team_id: None,
            settings,
            pricing_settings,
            resolver: resolver_for(request),
            max_recurse_depth: max_recurse_depth_for_request(request),
            database,
            route_template: request
                .extensions()
                .get::<MatchedPath>()
                .map(|matched| matched.as_str().to_owned()),
            tools,
            admin_only_routes,
            team_allowed_routes,
            route_registry,
            user_id_query: form_urlencoded::parse(query.as_bytes())
                .filter(|(name, _)| *name == "user_id")
                .map(|(_, value)| value.into_owned())
                .last(),
        },
    )))
}

pub(crate) async fn prefetched(
    mut stage: Box<CommonChecksStageInput>,
) -> Result<StageInput, StageFailure> {
    prefetch(&mut stage).await.map_err(stage_failure)?;
    Ok(StageInput::AuthCommonChecks(stage))
}

// common_checks over the rows the rule resolved and the collaborators the state wired
pub(crate) async fn prefetch(stage: &mut CommonChecksStageInput) -> Result<(), CommonChecksError> {
    let Some(rule) = stage.rule.as_deref() else {
        return Ok(());
    };
    let mut token = rule.auth.clone();
    let extras = StageExtras {
        database: stage.database,
        resolver: &stage.resolver,
        route_registry: &stage.route_registry,
        admin_only_routes: &stage.admin_only_routes,
        team_allowed_routes: &stage.team_allowed_routes,
        user_id_query: stage.user_id_query.as_deref(),
        route_template: stage.route_template.as_deref(),
        tools: stage.tools.as_deref(),
    };
    #[rustfmt::skip] // two fields a line keeps the stage wiring within clippy's line limit
    let mut request = RequestState {
        route: &stage.route, method: stage.method.as_deref(),
        headers: Some(&stage.headers), query: Some(&stage.query),
        endpoint_marker: None, path_params: &stage.path_params,
        team_id: stage.team_id.as_deref(), body: &mut stage.body,
        token: token.as_mut(), team: rule.team.as_ref(),
        team_cached: rule.team_cached.as_ref(), project: rule.project.as_ref(),
        user: rule.user.as_ref(), user_budget: rule.user.as_ref().and_then(UserBudget::from_row),
        end_user: rule.end_user.as_ref(), global_spend: rule.global_spend,
        skip_budget_checks: rule.skip_budget_checks, settings: stage.settings,
        pricing_settings: stage.pricing_settings, trace_headers: &stage.trace_headers,
    };
    run_checks(&mut request, rule, &extras, stage.max_recurse_depth).await?;
    store_token(rule, token);
    Ok(())
}

// the stage fields the collaborators read, borrowed apart so the request keeps the body mutably
struct StageExtras<'stage> {
    database: bool,
    resolver: &'stage RequestModelResolver,
    route_registry: &'stage PassThroughRegistry,
    admin_only_routes: &'stage [String],
    team_allowed_routes: &'stage [String],
    user_id_query: Option<&'stage str>,
    route_template: Option<&'stage str>,
    tools: Option<&'stage ToolNameExtractors>,
}

// the registered routes, team routes and admin-only list the final route check reads
fn server_routes(
    state: Option<&Arc<ServerState>>,
) -> (Vec<String>, Vec<String>, PassThroughRegistry) {
    state.map_or_else(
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

fn tenant_inputs(state: Option<&Arc<ServerState>>) -> (bool, Option<Arc<ToolNameExtractors>>) {
    state.map_or_else(
        || (false, None),
        |server| {
            (
                server.auth_tenant_budgets.database,
                server.auth_policy_support.extractors.clone(),
            )
        },
    )
}

fn settings_for(state: Option<&Arc<ServerState>>) -> (CommonSettings, PricingSettings) {
    let settings = state.map_or_else(CommonSettings::default, |server| {
        let startup = *server.auth_common_checks.settings;
        let shared = &server.shared;
        // common_checks reads the module attribute per request, which a stored row sets
        CommonSettings {
            block_unpriced: shared.config_sync.runtime_overrides.current(
                "block_requests_for_models_without_pricing",
                &startup.block_unpriced,
                |value| parse_block_unpriced(value, &shared.environment),
            ),
            apply_user_budget_to_team_keys: startup.apply_user_budget_to_team_keys,
        }
    });
    let pricing_settings = state.map_or_else(PricingSettings::default, |server| {
        *server.auth_pricing.settings
    });
    (settings, pricing_settings)
}

// WebSocket auth carries the decoded route in its synthetic body input, which the URI re-encodes
fn request_route(request: &Request<Body>) -> String {
    if request.extensions().get::<WebSocketBody>().is_none() {
        return request.uri().path().to_owned();
    }
    if let Some(input) = request.extensions().get::<RequestBodyInput>() {
        return input.route_path.clone();
    }
    decoded_route_path(request.uri().path()).unwrap_or_else(|| request.uri().path().to_owned())
}

// LiteLLM reads the parsed JSON or form body the auth chain already buffered
fn request_body(request: &Request<Body>, body: Option<&Bytes>) -> JsonObject {
    let content_type = if request.extensions().get::<WebSocketBody>().is_some() {
        "application/json"
    } else {
        request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    };
    let Some(bytes) = body else {
        return JsonObject::new();
    };
    request_object(bytes, content_type).unwrap_or_default()
}

// the trace headers B1105 reads, name to value, with an unreadable value dropped
fn trace_headers(request: &Request<Body>) -> IndexMap<String, String> {
    request
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}
