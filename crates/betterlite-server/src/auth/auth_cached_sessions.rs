use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::auth_cached_sessions::admin::check_presented_admin_expiry;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_errors::request_state::ReceivedClock as _;
use betterlite_config::sections::auth_context_sources::DEFAULT_MINIMUM_KEY_LENGTH;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

use crate::auth::auth_context_sources::PreAuthenticated;
use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{AuthContext, CarriedStageInput, StageFailure, StageInput};
use crate::auth::auth_key_lookup::key_headers::extract_key;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

pub mod rule;
mod tests;

pub(crate) fn session(presented: Option<&SecretString>, master: Option<&SecretString>) -> bool {
    let (Some(key), Some(configured)) = (presented, master) else {
        return false;
    };
    bool::from(
        key.expose_secret()
            .as_bytes()
            .ct_eq(configured.expose_secret().as_bytes()),
    )
}

pub struct CachedSessionsStep;

impl CredentialStep for CachedSessionsStep {
    const STAGE: CredentialStage = CredentialStage::CachedSessions;
    type Rule = rule::CachedSessionsRule;
    type Input = CarriedStageInput;

    // The pipeline resolves the presented key before the loop and parks the trusted caller here; an expired admin stops before the handoff.
    fn stage_input(
        request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        _body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let context = request
            .extensions()
            .get::<PreAuthenticated>()
            .map(|pre| pre.0.clone())
            .or_else(|| authenticated.cloned())
            .ok_or(AuthenticationFailure::Missing)?;
        guard_expired_admin(&context, request)?;
        Ok(StageInput::Credential(CredentialInput::CachedSessions(
            Box::new(CarriedStageInput { context }),
        )))
    }

    // the caller is already resolved, so this stage has no asynchronous read step
    fn prefetched(
        input: Box<CarriedStageInput>,
    ) -> Pin<Box<dyn Future<Output = Result<Box<CarriedStageInput>, StageFailure>> + Send>> {
        Box::pin(ready(Ok(input)))
    }

    fn run_stage(input: &CarriedStageInput) -> Result<AuthContext, StageFailure> {
        Ok(input.context.clone())
    }
}

// A cached PROXY_ADMIN key is rejected before the caller continues; no eviction handle is reachable here, so the entry expires by TTL (docs/deviations/B876.yaml).
fn guard_expired_admin(context: &AuthContext, request: &Request<Body>) -> Result<(), StageFailure> {
    let Some(token) = context.principal.source_key.0.as_ref() else {
        return Ok(());
    };
    let Some(presented) = extract_key(request.headers()) else {
        return Ok(());
    };
    let state = request.extensions().get::<Arc<ServerState>>();
    let now = state.map_or_else(chrono::Utc::now, |server| {
        server.virtual_key_auth.clock.now()
    });
    let minimum_custom_key_length = state.map_or(DEFAULT_MINIMUM_KEY_LENGTH, |server| {
        server.auth_cached_sessions.minimum_custom_key_length
    });
    check_presented_admin_expiry(
        token,
        &presented,
        now.fixed_offset(),
        minimum_custom_key_length,
    )
    .map_err(|failure| {
        StageFailure::Credential(
            CredentialStage::CachedSessions,
            Box::new(as_proxy_exception(&failure).exception().clone()),
        )
    })
}
