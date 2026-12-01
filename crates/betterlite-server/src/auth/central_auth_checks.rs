use std::sync::{Arc, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::{CentralChecksDeps, CentralChecksInput};
use betterlite_auth::central_auth_checks::order::run_centralized_common_checks;
use betterlite_config::sections::central_auth_checks::Settings as CentralSettings;

use self::rule::{CentralAuthChecksRule, CentralAuthChecksStageInput};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::query_json;
use crate::auth::request_body_safety::request_object;
use crate::auth::route_match::decoded_route_path;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

pub mod rule;
mod tests;

// the authentication service inserts the rule once it resolved the caller; without one the stage is inert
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
        .get::<Arc<CentralAuthChecksRule>>()
        .cloned();
    let state = request.extensions().get::<Arc<ServerState>>();
    let settings = state.map_or_else(CentralSettings::default, |server| {
        server.central_auth_checks.settings.as_ref().clone()
    });
    let database = state.is_some_and(|server| server.auth_tenant_budgets.database);
    let path = request.uri().path();
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let parsed = body
        .and_then(|bytes| request_object(bytes, content_type))
        .unwrap_or_default();
    Ok(StageInput::CentralAuthChecks(Box::new(
        CentralAuthChecksStageInput {
            context,
            rule,
            route: decoded_route_path(path).unwrap_or_else(|| path.to_owned()),
            method: Some(request.method().as_str().to_uppercase()),
            headers: request.headers().clone(),
            query: query_json(request.uri().query()),
            body: parsed,
            settings,
            database,
        },
    )))
}

pub(crate) async fn prefetched(
    mut stage: Box<CentralAuthChecksStageInput>,
) -> Result<StageInput, StageFailure> {
    prefetch(&mut stage).await.map_err(stage_failure)?;
    Ok(StageInput::CentralAuthChecks(stage))
}

// _run_centralized_common_checks over the rows the rule resolved and the collaborators the composition wired
pub(crate) async fn prefetch(
    stage: &mut CentralAuthChecksStageInput,
) -> Result<(), CentralChecksError> {
    let Some(rule) = stage.rule.as_deref() else {
        return Ok(());
    };
    let deps = CentralChecksDeps {
        fetches: &*rule.fetches,
        end_users: &*rule.end_users,
        org: &rule.org,
        outage: &rule.outage,
        default_budget: &*rule.default_budget,
        policy: &*rule.policy,
        metadata: &*rule.metadata,
        counters: &*rule.counters,
        skip: &*rule.skip,
    };
    let mut token = rule.auth.clone();
    let mut input = CentralChecksInput {
        route: &stage.route,
        method: stage.method.as_deref(),
        headers: &stage.headers,
        query: &stage.query,
        request_data: &mut stage.body,
        token: &mut token,
        force_virtual_key_checks: rule.force_virtual_key_checks.0,
        settings: &stage.settings,
        database: stage.database,
        custom_auth_configured: rule.custom_auth_configured.0,
        no_auth_dev_mode: rule.no_auth_dev_mode.0,
        additional_public_route: rule.additional_public_route.0,
    };
    run_centralized_common_checks(&mut input, &deps).await?;
    *rule.applied.lock().unwrap_or_else(PoisonError::into_inner) = Some(token);
    Ok(())
}

// the checks run inside the protected block, so B757 renders their failure
fn stage_failure(error: CentralChecksError) -> StageFailure {
    let exception = match error {
        CentralChecksError::Failure(failure) => as_proxy_exception(&failure).exception().clone(),
        CentralChecksError::Proxy(exception) => *exception,
    };
    StageFailure::CentralAuthChecks(Box::new(exception))
}
