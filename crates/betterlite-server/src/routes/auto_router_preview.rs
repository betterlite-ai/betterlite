mod access;
mod tests;

use crate::{
    app::inference::router_completion::router_completion,
    auth::auth_identity::AuthContext,
    error_body::{denial_response, unauthenticated},
    routes::{
        model_management::{available_models_for_user, error::RouteError},
        with_request_timeout,
    },
    routing::automatic_router_pipeline::{ServerHook, complexity::preview::preview},
    state::{ServerState, shared::shared_stores},
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Extension, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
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
use betterlite_server_inference::{
    auto_router_preview::{
        decision::{self, DecisionError as Error},
        route_probe,
    },
    router_preview_validation::{MAX_BYTES, authorize, error::PreviewError},
};
use betterlite_server_management::{
    member_router_writes::body::CONFIG_FIELD,
    model_listing::ModelListingError,
    model_management::error::DependencyError,
    model_write_fields::{
        error::{Detail, Rejection},
        teams::{TeamRows, WriterTeamRows},
    },
};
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
    request.prepare();
    let source = access::Source {
        state,
        router: &router,
        key,
        parts: &parts,
    };
    let actor = Box::pin(source.actor(&mut request, access)).await?;
    let visible =
        available_models_for_user(state, Arc::clone(&router), key, request.team_id.as_deref());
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
    let classify = |kwargs| preview(&hook, &request, kwargs, builds);
    Box::pin(decision::preview(&request, &actor, classify, visible)).await
}

fn deadline(state: &ServerState) -> Result<Instant, PreviewError> {
    let seconds = state.config.sections.routing_timeouts.global.seconds;
    let start = Instant::now();
    let timeout = Duration::try_from_secs_f64(seconds).map_err(|_| PreviewError::Unavailable)?;
    start.checked_add(timeout).ok_or(PreviewError::Unavailable)
}

fn failure(error: Error) -> Response {
    let (status, detail) = match error {
        Error::EmptyId => return issue("saved_model_id", false),
        Error::Section(source, negative) => {
            let (ConfigError::InvalidScalar { path, .. }
            | ConfigError::MissingEnvironment { path, .. }
            | ConfigError::InvalidFloat { path, .. }
            | ConfigError::InvalidInteger { path, .. }) = &*source
            else {
                return issue(CONFIG_FIELD, false);
            };
            return issue(path, negative);
        }
        Error::Decode(source) => return issue(&source.path().to_string(), false),
        Error::Tier(_) | Error::Defaults(_) => return issue("tier_model_configs", false),
        Error::Invalid(PreviewError::Body(issue)) => return issue.typed(&[]).into_response(),
        Error::Invalid(source) => return reject(source.rejection()),
        Error::Central(CentralChecksError::Failure(failure)) => {
            return denial_response(as_proxy_exception(&failure).exception());
        }
        Error::Central(CentralChecksError::Proxy(source)) => return denial_response(&source),
        Error::Foreign => (StatusCode::FORBIDDEN, Detail::Message(error.to_string())),
        Error::WrongKind => (StatusCode::BAD_REQUEST, Detail::Message(error.to_string())),
        Error::Missing => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Detail::Error(error.to_string()),
        ),
        Error::Listing(source) => return listing_error(*source),
        Error::Worker(_) | Error::Actor(_) | Error::Metadata(_) => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Error::NoDecision
        | Error::Config(_)
        | Error::Configuration(_)
        | Error::Messages(_)
        | Error::Routing(_) => (StatusCode::BAD_REQUEST, Detail::Error(error.to_string())),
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
    let detail = Detail::Error(format!(
        "Team doesn't exist in db. Team={}. Create team via `/team/new` call.",
        team.team_id
    ));
    let status = error.status();
    reject(Rejection { status, detail })
}

fn issue(path: &str, negative: bool) -> Response {
    let name = path.split_once(CONFIG_FIELD).map_or(path, |(_, tail)| tail);
    let mut loc = vec![LocPart::Field("body".to_owned())];
    if name != "saved_model_id" {
        loc.push(LocPart::Field(CONFIG_FIELD.to_owned()));
    }
    let key = name.trim_start_matches('.');
    if !matches!(key, "classifier_llm_config" | "jev_classifier_config") {
        let suffix = name.strip_suffix(".keywords").unwrap_or(name);
        for part in suffix.split(['.', '[', ']']).filter(|s| !s.is_empty()) {
            let field = |_| LocPart::Field(part.to_owned());
            loc.push(part.parse().map_or_else(field, LocPart::Index));
        }
    }
    let (kind, msg) = validation(name.rsplit('.').next().unwrap_or_default(), negative);
    let detail = [ValidationIssue { kind, loc, msg }];
    let body = Json(DetailBody { detail });
    (StatusCode::UNPROCESSABLE_ENTITY, body).into_response()
}

fn validation(field: &str, negative: bool) -> (&'static str, &'static str) {
    let minimum = "greater_than_equal";
    match field {
        "saved_model_id" => (
            "string_too_short",
            "String should have at least 1 character",
        ),
        "circuit_breaker_cooldown_seconds"
        | "session_affinity_ttl_seconds"
        | "classifier_plugin_timeout_ms"
        | "classifier_context_per_turn_chars"
        | "stall_escalation_window"
        | "cache_aware_routing_timeout_ms"
        | "timeout_seconds" => ("greater_than", "Input should be greater than 0"),
        "max_images" | "max_output_tokens" | "timeout_ms" => {
            (minimum, "Input should be greater than or equal to 1")
        }
        "stall_escalation_repeat_threshold" => {
            (minimum, "Input should be greater than or equal to 2")
        }
        "match_threshold" if !negative => {
            ("less_than_equal", "Input should be less than or equal to 1")
        }
        "match_threshold"
        | "classifier_context_window_size"
        | "classifier_context_budget_chars"
        | "tier_distance_penalty"
        | "cache_aware_routing_output_tokens"
        | "threshold_step" => (minimum, "Input should be greater than or equal to 0"),
        "keywords" => (
            "value_error",
            "Value error, keyword_tier_rules entries must contain at least one non-empty keyword",
        ),
        "model" => ("missing", "Field required"),
        "classifier_llm_config" | "jev_classifier_config" => {
            ("value_error", "Invalid classifier settings")
        }
        _ => ("value_error", "Invalid router field"),
    }
}
