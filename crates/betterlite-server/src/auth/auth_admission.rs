use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use betterlite_auth::auth_admission::error::AdmissionFailure;
use betterlite_auth::auth_admission::input::{
    AdmissionDeps, AdmissionOutcome, AuthorizeInput, SharedModelResolver,
};
use betterlite_auth::auth_admission::order::authorize_request;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_errors::handler::{AuthErrorHandler, HandlerError};
use betterlite_auth::auth_request_policy::ip::RequestProvenance;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;

use self::rule::{AuthAdmissionRule, AuthAdmissionStageInput};
use crate::auth::auth_errors::ServerPorts;
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::query_json;
use crate::auth::request_body_safety::request_object;
use crate::auth::route_match::decoded_route_path;
use crate::error_body::AuthenticationFailure;

pub(crate) mod install;
pub(crate) mod names;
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
        .get::<Arc<AuthAdmissionRule>>()
        .cloned();
    let path = request.uri().path();
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let parsed = body
        .and_then(|bytes| request_object(bytes, content_type))
        .unwrap_or_default();
    Ok(StageInput::AuthAdmission(Box::new(
        AuthAdmissionStageInput {
            context,
            rule,
            route: decoded_route_path(path).unwrap_or_else(|| path.to_owned()),
            method: Some(request.method().as_str().to_uppercase()),
            body: parsed,
            headers: request.headers().clone(),
            query: query_json(request.uri().query()),
            forwarded_for: forwarded(request),
            force_virtual_key_checks: false,
        },
    )))
}

pub(crate) async fn prefetched(
    mut stage: Box<AuthAdmissionStageInput>,
) -> Result<StageInput, StageFailure> {
    prefetch(&mut stage).await.map_err(stage_failure)?;
    Ok(StageInput::AuthAdmission(stage))
}

// the whole admission order runs here, on the body this stage hands the checks and then forward
pub(crate) async fn prefetch(stage: &mut AuthAdmissionStageInput) -> Result<(), AdmissionFailure> {
    let Some(rule_slot) = stage.rule.as_ref() else {
        return Ok(());
    };
    let rule = Arc::clone(rule_slot);
    let slot = &rule.state.auth_errors;
    let (Some(routes), Some(redactor)) = (slot.routes.as_ref(), slot.redactor.as_ref()) else {
        return Ok(());
    };
    let ports = ServerPorts { hook: slot.hook() };
    // the protected block delegates its rejection to B757, outage recovery included
    let handler = AuthErrorHandler {
        ports: &ports,
        settings: slot.settings,
        routes,
        redactor,
    };
    let resolver: &SharedModelResolver<'_> = &*rule.resolve_model;
    let deps = AdmissionDeps {
        registry: &rule.registry,
        names: &*rule.names,
        resolve_model: resolver,
        managed: rule.managed.as_deref(),
        checks: &*rule.checks,
        end_users: &*rule.end_users,
        handler: &handler,
    };
    let mut token = rule.auth.clone();
    let outcome = authorize_request(authorize_input(&rule, stage, &mut token), &deps).await?;
    let recovered = match &outcome {
        AdmissionOutcome::Proceed => false,
        AdmissionOutcome::Recovered(_identity) => true,
    };
    let applied = match outcome {
        AdmissionOutcome::Proceed => token,
        AdmissionOutcome::Recovered(identity) => *identity,
    };
    rule.recovered.store(recovered, Ordering::Release);
    *rule.applied.lock().unwrap_or_else(PoisonError::into_inner) = Some(applied);
    Ok(())
}

// The request facts the admission order reads: the stage's body and route, and the rule's model names.
fn authorize_input<'stage>(
    rule: &'stage AuthAdmissionRule,
    stage: &'stage mut AuthAdmissionStageInput,
    token: &'stage mut UserAPIKeyAuth,
) -> AuthorizeInput<'stage> {
    AuthorizeInput {
        token,
        request_data: &mut stage.body,
        route: &stage.route,
        method: stage.method.as_deref(),
        headers: &stage.headers,
        query: &stage.query,
        path_model: rule.path_model.as_deref(),
        path_model_name: rule.path_model_name.as_deref(),
        cli_model: rule.cli_model.as_deref(),
        api_key: &rule.api_key,
        force_virtual_key_checks: stage.force_virtual_key_checks || rule.force_virtual_key_checks,
        provenance: RequestProvenance {
            forwarded_for: stage.forwarded_for.as_deref(),
            client_host: None,
        },
        scope_headers: Some(&stage.headers),
    }
}

// A route or end-user failure stayed outside the protected block, so B757 already answered the ones inside it
fn stage_failure(failure: AdmissionFailure) -> StageFailure {
    match failure {
        AdmissionFailure::Route(exception) => StageFailure::AuthAdmission(exception),
        AdmissionFailure::Model(error) => {
            tracing::debug!(error = %error, "the admission model rewrite failed");
            StageFailure::Unhandled
        }
        AdmissionFailure::Handled(HandlerError::Rejected(raised)) => {
            StageFailure::AuthAdmission(Box::new(raised.failure.exception().clone()))
        }
        AdmissionFailure::Handled(HandlerError::Hook(_) | HandlerError::Identity(_)) => {
            StageFailure::Unhandled
        }
        AdmissionFailure::EndUser(error) => {
            StageFailure::AuthAdmission(Box::new(end_user_exception(&error)))
        }
    }
}

fn end_user_exception(error: &CentralChecksError) -> ProxyException {
    match error {
        CentralChecksError::Failure(failure) => as_proxy_exception(failure).exception().clone(),
        CentralChecksError::Proxy(exception) => (**exception).clone(),
    }
}

fn forwarded(request: &Request<Body>) -> Option<String> {
    request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}
