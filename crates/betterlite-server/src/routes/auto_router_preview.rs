mod access;
mod tests;

use super::model_management::{available_models_for_user, error::RouteError};
use super::with_request_timeout;
use crate::app::inference::router_completion::router_completion;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{denial_response, unauthenticated};
use crate::routing::auto_router_preview::route_probe;
use crate::routing::automatic_router_pipeline::{ServerHook, complexity::preview::preview};
use crate::state::{ServerState, shared::shared_stores};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Extension, Request, State},
    http::StatusCode,
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_auth::{
    auth_errors::conversion::as_proxy_exception, central_auth_checks::error::CentralChecksError,
    resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_config::loader::ConfigError;
use betterlite_error::envelope::DetailBody;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::auto_router_preview::constraints::Kind;
use betterlite_server_inference::{
    auto_router_preview::decision::{self, DecisionError as Error},
    router_preview_validation::{MAX_BYTES, authorize, error::PreviewError},
};
use betterlite_server_management::member_router_writes::body::CONFIG_FIELD;
use betterlite_server_management::model_listing::ModelListingError;
use betterlite_server_management::model_management::error::DependencyError;
use betterlite_server_management::model_write_fields::error::{Detail, Rejection};
use betterlite_server_management::model_write_fields::teams::{TeamRows, WriterTeamRows};
use betterlite_server_spend::cost_settings_routes::decode::{LocPart, ValidationIssue};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::Instant};

const PATH: &str = "/auto_router/test_routing";

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let router = Router::new()
        .route(PATH, post(handle))
        .with_state((Arc::clone(state), Arc::new(Semaphore::new(4))));
    with_request_timeout(router)
}

async fn handle(
    State((state, builds)): State<(Arc<ServerState>, Arc<Semaphore>)>,
    auth: Option<Extension<AuthContext>>,
    http: Request,
) -> Response {
    let Some(key) = auth.and_then(|Extension(context)| context.principal.source_key.0) else {
        return unauthenticated();
    };
    match Box::pin(run(&state, &key, http, builds)).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => failure(error),
    }
}

async fn run(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    http: Request,
    builds: Arc<Semaphore>,
) -> Result<decision::Response, Error> {
    let (parts, body) = http.into_parts();
    let bytes = to_bytes(body, MAX_BYTES)
        .await
        .map_err(|_| PreviewError::TooLarge)?;
    let mut request = route_probe(&bytes)?;
    let caller = TeamCaller::try_from(key).map_err(|_source| PreviewError::NoAccess)?;
    let teams = shared_stores(&state.shared).map(|stores| WriterTeamRows { stores });
    let rows = teams.as_ref().map(|source| -> &dyn TeamRows { source });
    let access = authorize(&caller, request.team_id.as_deref(), rows).await?;
    let router = state.shared.router.get().ok_or(Error::Missing)?;

    let source = access::Source { state, key, parts };
    let actor = Box::pin(source.actor(&mut request, access, &router)).await?;

    let completion = router_completion(state).map_err(|_error| PreviewError::Unavailable)?;
    let hook = ServerHook {
        state,
        router: &router,
        caller: Some(&actor),
        eligibility: completion.eligibility.as_ref(),
        surface: Surface::Chat,
        compaction: None,
        model_hop_armed: false,
        deadline: deadline(state)?,
        on_decision: None,
    };
    let kwargs = decision::kwargs(&request, &actor)?;
    let operation = preview(&hook, &request, kwargs, builds);
    let result = Box::pin(operation).await?.ok_or(Error::NoDecision)?;
    let decision = result.routing_decision.ok_or(Error::NoDecision)?;
    let team = request.team_id.as_deref();
    let names = available_models_for_user(state, Some(router), key, team).await?;
    Ok(decision::Response {
        routed_model_configured: names.contains(&result.model),
        routed_model: result.model,
        routing_decision: decision,
    })
}

fn deadline(state: &ServerState) -> Result<Instant, PreviewError> {
    let seconds = state.config.sections.routing_timeouts.global.seconds;
    let start = Instant::now();
    let timeout = Duration::try_from_secs_f64(seconds).map_err(|_| PreviewError::Unavailable)?;
    start.checked_add(timeout).ok_or(PreviewError::Unavailable)
}

fn failure(error: Error) -> Response {
    let problem = || Detail::Error(error.to_string());
    let (status, detail) = match error {
        Error::Fields(issues) => return validation(&issues),
        Error::Policy(_) | Error::Defaults(_) | Error::Projection(_) => {
            return validation(&[(String::new(), Kind::Value)]);
        }
        Error::Section(source) => return section(&source),
        Error::Decode(source) => return validation(&[(source.path().to_string(), Kind::Value)]),
        Error::Tier(_) => return validation(&[("tier_model_configs".to_owned(), Kind::Value)]),
        Error::Invalid(PreviewError::Body(issue)) => return issue.typed(&[]).into_response(),
        Error::Invalid(source) => return reject(source.rejection()),
        Error::Central(CentralChecksError::Failure(failure)) => {
            return denial_response(as_proxy_exception(&failure).exception());
        }
        Error::Central(CentralChecksError::Proxy(source)) => return denial_response(&source),
        Error::Foreign => (StatusCode::FORBIDDEN, Detail::Message(error.to_string())),
        Error::WrongKind => (StatusCode::BAD_REQUEST, Detail::Message(error.to_string())),
        Error::Missing => (StatusCode::INTERNAL_SERVER_ERROR, problem()),
        Error::Listing(source) => return listing_error(*source),
        Error::Worker(_) | Error::Actor(_) | Error::Metadata(_) => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Error::NoDecision
        | Error::Config(_)
        | Error::Configuration(_)
        | Error::Messages(_)
        | Error::Routing(_) => (StatusCode::BAD_REQUEST, problem()),
    };
    reject(Rejection { status, detail })
}

fn reject(refusal: Rejection) -> Response {
    match refusal.detail {
        Detail::Message(detail) => (refusal.status, Json(DetailBody { detail })).into_response(),
        Detail::Error(message) => {
            let detail = BTreeMap::from([("error", message)]);
            (refusal.status, Json(DetailBody { detail })).into_response()
        }
        Detail::Proxy(exception) => denial_response(&exception),
    }
}

fn listing_error(source: DependencyError) -> Response {
    let DependencyError::Listing(error @ ModelListingError::TeamNotFound(team)) = &source else {
        return RouteError::Dependency(source).into_response();
    };
    let id = &team.team_id;
    let message = format!("Team doesn't exist in db. Team={id}. Create team via `/team/new` call.");
    let detail = Detail::Error(message);
    let status = error.status();
    reject(Rejection { status, detail })
}

fn section(source: &ConfigError) -> Response {
    let (ConfigError::InvalidScalar { path, .. }
    | ConfigError::InvalidFloat { path, .. }
    | ConfigError::InvalidInteger { path, .. }) = source
    else {
        return validation(&[(String::new(), Kind::Value)]);
    };
    let kind = match path.rsplit('.').next().unwrap_or_default() {
        "model" => Kind::Missing,
        "max_images"
        | "timeout_ms"
        | "stall_escalation_repeat_threshold"
        | "classifier_context_window_size"
        | "classifier_context_budget_chars"
        | "tier_distance_penalty"
        | "cache_aware_routing_output_tokens" => Kind::Minimum,
        "classifier_context_per_turn_chars"
        | "stall_escalation_window"
        | "session_affinity_ttl_seconds"
        | "circuit_breaker_cooldown_seconds"
        | "timeout_seconds"
        | "cache_aware_routing_timeout_ms"
        | "classifier_plugin_timeout_ms" => Kind::Positive,
        _ => Kind::Value,
    };
    validation(&[(path.clone(), kind)])
}

fn validation(fields: &[(String, Kind)]) -> Response {
    let detail: Vec<_> = fields.iter().map(issue).collect();
    let body = Json(DetailBody { detail });
    (StatusCode::UNPROCESSABLE_ENTITY, body).into_response()
}

fn issue((path, reason): &(String, Kind)) -> ValidationIssue {
    let name = path.rsplit(CONFIG_FIELD).next().unwrap_or_default();
    let field = |name_part: &str| LocPart::Field(name_part.to_owned());
    let mut loc = vec![field("body")];
    if name != "saved_model_id" {
        loc.push(field(CONFIG_FIELD));
    }
    let parts = name.split(['.', '[', ']']);
    for part in parts.filter(|item| !item.is_empty()) {
        if matches!(part, "classifier_llm_config" | "jev_classifier_config") && name.ends_with(part)
        {
            break;
        }
        if part != "keywords" || *reason != Kind::Value {
            loc.push(part.parse().map_or_else(|_| field(part), LocPart::Index));
        }
    }
    let short = "String should have at least 1 character";
    let empty = "List should have at least 1 item after validation, not 0";
    let (kind, msg) = match reason {
        Kind::ShortId => ("string_too_short", short),
        Kind::Empty => ("too_short", empty),
        Kind::Missing => ("missing", "Field required"),
        Kind::Positive => ("greater_than", "Input should be greater than 0"),
        Kind::Minimum => ("greater_than_equal", "Input is below the allowed minimum"),
        Kind::Maximum => ("less_than_equal", "Input exceeds the allowed maximum"),
        Kind::Extra => ("extra_forbidden", "Extra inputs are not permitted"),
        Kind::Value => ("value_error", "Invalid classifier settings"),
    };
    ValidationIssue { kind, loc, msg }
}
