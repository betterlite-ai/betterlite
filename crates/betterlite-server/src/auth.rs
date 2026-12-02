pub mod auth_admission;
pub mod auth_backend_dispatch;
pub mod auth_cached_sessions;
pub mod auth_common_checks;
pub mod auth_context_sources;
pub mod auth_end_users;
pub mod auth_errors;
pub mod auth_headers;
pub mod auth_identity;
pub mod auth_key_budgets;
pub mod auth_key_lookup;
pub mod auth_key_validation;
pub mod auth_model_budgets;
pub mod auth_model_grants;
pub mod auth_model_lists;
pub mod auth_model_patterns;
pub mod auth_org_lookup;
pub mod auth_policy_support;
pub mod auth_pricing;
pub mod auth_request_models;
pub mod auth_request_policy;
pub mod auth_resource_grants;
pub mod auth_route_patterns;
pub mod auth_route_policy;
pub mod auth_stage_loop;
pub mod auth_tag_budgets;
pub mod auth_tenant_budgets;
pub mod body_buffering;
pub mod budget_admission_handoff;
pub mod carried_context;
pub mod central_auth_checks;
pub mod current_spend;
pub mod end_user_identity;
pub mod entity_model_access;
pub mod failures;
pub mod identity_store;
pub mod jwt_db_teams;
pub mod jwt_key_resolution;
pub mod jwt_keys;
pub mod jwt_permissions;
pub mod jwt_provisioning;
pub mod jwt_team_authorization;
pub mod jwt_team_selection;
pub mod jwt_verification;
pub mod key_context;
pub mod key_prefix;
pub mod master_database_auth;
pub mod model_grant_intersection;
pub mod oauth_tokens;
pub mod organization_route_policy;
pub mod request_body_safety;
pub mod route_match;
pub mod team_budget_admission;
pub mod trusted_network;
pub mod virtual_key_routes;

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, PoisonError},
};

use betterlite_auth::auth_request_models::catalog::{EmptyCatalog, RequestModelResolver};
use betterlite_models::{decisions::Json, model_registration::JsonObject};

use crate::auth::auth_context_sources::{model_stage_input, rewrite};
use crate::auth::auth_identity::{AuthBackend, AuthContext, StageFailure, StageInput};
use crate::auth::auth_key_lookup::ConfiguredMasterKey;
use crate::auth::auth_key_lookup::key_headers::{extract_key, headers_json};
use crate::auth::auth_model_budgets::SharedViews;
use crate::auth::auth_model_patterns::{
    ModelPatternStageInput, max_recurse_depth_for_request, rule_for_request,
};
use crate::auth::auth_request_models::{CoreDecoders, resolve};
use crate::auth::failures::request_model_failure;
use crate::auth::route_match::PUBLIC_HEALTH_PATHS;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Request, header};
use axum::middleware::Next;
use axum::response::Response;
use secrecy::{ExposeSecret as _, SecretString};

pub(crate) use self::auth_identity::{prefetch_stage, stage_input};

pub(crate) async fn authenticate(
    State(master_key_state): State<Option<SecretString>>,
    mut request: Request<Body>,
    next: Next,
    failure_response: fn(&StageFailure) -> Response,
) -> Response {
    if PUBLIC_HEALTH_PATHS.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    // the production pipeline owns the OAuth, credential and stage work once the state layer is present
    if let Some(state) = request.extensions().get::<Arc<ServerState>>().cloned() {
        return crate::virtual_key_auth::authenticate(
            state,
            master_key_state,
            request,
            next,
            failure_response,
        )
        .await;
    }
    // both OAuth2 branches run before LiteLLM reads the master key, so they run here too
    let pre_stage = oauth_tokens::pre_stage(
        request.headers(),
        request.uri().path(),
        request.extensions(),
    )
    .await;
    match pre_stage {
        oauth_tokens::PreStage::Skipped => {}
        oauth_tokens::PreStage::Authenticated(context) => {
            request.extensions_mut().insert(*context);
            return next.run(request).await;
        }
        oauth_tokens::PreStage::Rejected(failure) => {
            let context = auth_errors::FailureContext::of(&request, None);
            return context.respond(&failure, failure_response).await;
        }
    }
    let Some(master_key) = master_key_state.as_ref() else {
        return next.run(request).await;
    };
    let extensions = request.extensions_mut();
    extensions.insert(ConfiguredMasterKey(master_key.clone()));
    extensions.insert(SharedViews::default());
    let prepared = match rewrite::prepare(request, master_key, failure_response).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let pipeline = auth_stage_loop::run_stages(prepared, master_key, failure_response);
    match Box::pin(pipeline).await {
        Ok((mut staged, authenticated, body)) => {
            let rewritten = rewritten_body(&mut staged, body);
            after_stages(staged, authenticated, rewritten, next, failure_response).await
        }
        Err(response) => *response,
    }
}

// the handoff's future is large, so it is boxed here rather than at the middleware's call site
type AfterStages = Pin<Box<dyn Future<Output = Response> + Send>>;

// the handoff runs on the request the stages accepted, before anything downstream reads it
fn after_stages(
    staged: Request<Body>,
    authenticated: Option<AuthContext>,
    rewritten: Option<Bytes>,
    next: Next,
    failure_response: fn(&StageFailure) -> Response,
) -> AfterStages {
    Box::pin(async move {
        if let Some(handoff) = budget_admission_handoff::run(&staged, rewritten.as_ref())
            && let Err(failure) = handoff.execute().await
        {
            let context = auth_errors::FailureContext::of(&staged, rewritten.as_ref());
            return context.respond(&failure, failure_response).await;
        }
        auth_stage_loop::forward(staged, authenticated, rewritten, next).await
    })
}

// a per-model budget fallback rewrites the buffered body, which every downstream handler parses in place of the client's
pub(crate) fn rewritten_body(request: &mut Request<Body>, body: Option<Bytes>) -> Option<Bytes> {
    let snapshots = request
        .extensions()
        .get::<SharedViews>()
        .and_then(|shared| {
            shared
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
    let Some(views) = snapshots else {
        return body;
    };
    if let Some(parsed) = views.parsed_body.clone() {
        request.extensions_mut().insert(parsed);
    }
    let rewritten = views.serialized_body.clone().map(Bytes::from).or(body);
    request.extensions_mut().insert(views);
    rewritten
}

// the two model stages read the request model against the resolver before the patterns stage is built
pub(crate) fn resolver_stage_input(
    backend: AuthBackend,
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    resolver: &Arc<RequestModelResolver>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let stage = model_stage_input(request, context.clone(), resolver);
    // the request model stage only resolves, so it runs in the shared input builder
    let requested = resolve(&stage).map_err(|error| request_model_failure(&error))?;
    if backend == AuthBackend::AuthRequestModels {
        return Ok(StageInput::AuthRequestModels(Box::new(stage)));
    }
    let rule = rule_for_request(request);
    let depth = max_recurse_depth_for_request(request);
    Ok(StageInput::AuthModelPatterns(Box::new(
        ModelPatternStageInput {
            context,
            requested,
            rule,
            max_recurse_depth: depth,
        },
    )))
}

pub(crate) fn resolver_for(request: &Request<Body>) -> Arc<RequestModelResolver> {
    request
        .extensions()
        .get::<Arc<RequestModelResolver>>()
        .map_or_else(
            || {
                Arc::new(RequestModelResolver {
                    catalog: Arc::new(EmptyCatalog),
                    decoders: Arc::new(CoreDecoders),
                })
            },
            Arc::clone,
        )
}

fn master_key_stage(
    presented: Option<&SecretString>,
    master_key: &SecretString,
) -> Result<AuthContext, AuthenticationFailure> {
    let found = auth_key_lookup::master_key_context(presented, master_key).unwrap_or_default();
    found.ok_or_else(|| match presented {
        Some(key) if !key.expose_secret().is_empty() => AuthenticationFailure::Invalid,
        Some(_) | None => AuthenticationFailure::Missing,
    })
}

pub fn parse_key_header(name: &str, header_bytes: &[u8]) -> Option<SecretString> {
    if header_bytes.is_empty() {
        return None;
    }
    let header_value: String = header_bytes.iter().map(|byte| char::from(*byte)).collect();
    let token = if name == header::AUTHORIZATION.as_str() {
        key_prefix::strip_prefix(&header_value).unwrap_or_default()
    } else if name == "x-litellm-api-key" {
        key_prefix::strip_prefix(&header_value).unwrap_or(header_value)
    } else {
        header_value
    };
    Some(SecretString::from(token))
}

const MODEL_QUERY_KEYS: [&str; 2] = ["model", "target_model_names"];

pub(crate) fn query_json(query: Option<&str>) -> JsonObject {
    let mut object = JsonObject::new();
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        // LiteLLM reads these two query keys into the model candidates and nothing else
        if MODEL_QUERY_KEYS.contains(&name.to_lowercase().as_str()) {
            object.insert(name.into_owned(), Json::Text(value.into_owned()));
        }
    }
    object
}
