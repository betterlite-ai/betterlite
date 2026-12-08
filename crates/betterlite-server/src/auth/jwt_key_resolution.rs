use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::jwt_key_resolution::lookup::{managed_agent_denial, resolve_jwt_to_virtual_key};
use betterlite_auth::jwt_key_resolution::ports::{
    AutoRegisterDependencies, LookupDependencies, Resolution,
};
use betterlite_auth::jwt_key_resolution::register::auto_register_jwt_mapping;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::jwt_key_resolution::rule::{
    JwtKeyResolutionClaims, JwtKeyResolutionRule, JwtKeyResolutionStageInput,
};
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;
use crate::state::jwt_key_resolution::Services;

pub mod rule;
mod tests;

pub struct JwtKeyResolutionStep;

impl CredentialStep for JwtKeyResolutionStep {
    const STAGE: CredentialStage = CredentialStage::JwtKeyResolution;
    type Rule = JwtKeyResolutionRule;
    type Input = JwtKeyResolutionStageInput;

    fn stage_input(
        request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        _body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let Some(context) = authenticated.cloned() else {
            return Err(StageFailure::from(AuthenticationFailure::Missing));
        };
        if request.extensions().get::<Arc<Self::Rule>>().is_none() {
            return Ok(StageInput::Authenticated(Box::new(context)));
        }
        let Some(handover) = request.extensions().get::<JwtKeyResolutionClaims>() else {
            return Err(not_built());
        };
        let Some(state) = request.extensions().get::<Arc<ServerState>>() else {
            return Err(not_built());
        };
        let Some(services) = state.jwt_key_resolution.services() else {
            return Err(not_built());
        };
        Ok(StageInput::Credential(CredentialInput::JwtKeyResolution(
            Box::new(JwtKeyResolutionStageInput {
                context,
                claims: handover.claims.clone(),
                identity: handover.identity.clone(),
                managed_agent: handover.managed_agent,
                settings: state.jwt_key_resolution.settings.clone(),
                services,
                resolution: None,
            }),
        )))
    }

    fn prefetched(
        input: Box<Self::Input>,
    ) -> Pin<Box<dyn Future<Output = Result<Box<Self::Input>, StageFailure>> + Send>> {
        Box::pin(prefetched_stage(input))
    }

    // A mapped key authorizes the request as itself, while an unmapped claim keeps the JWT principal for team auth.
    fn run_stage(input: &Self::Input) -> Result<AuthContext, StageFailure> {
        let Some(resolved) = input.resolution.as_ref() else {
            return Err(StageFailure::Unhandled);
        };
        match resolved {
            Resolution::Key(key) => {
                let identity = key_identity(key);
                let mapped = Projection {
                    auth_method: AuthMethod::BearerJwt,
                    issuer: None,
                    subject_fallback: identity.token_hash,
                    scopes: &[],
                    credential_ref: Some(CredentialRef {
                        key_id: None,
                        token_id: identity.token_hash.map(str::to_owned),
                    }),
                    network: Some(input.context.principal.network.clone()),
                };
                Ok(AuthContext {
                    principal: principal_from_key(key, mapped),
                })
            }
            Resolution::Fallback => Ok(input.context.clone()),
            // prefetch turns a pending registration into the key it created, so this state never reaches a request
            Resolution::Pending(_) => Err(StageFailure::Unhandled),
        }
    }
}

async fn prefetched_stage(
    mut input: Box<JwtKeyResolutionStageInput>,
) -> Result<Box<JwtKeyResolutionStageInput>, StageFailure> {
    prefetch(&mut input).await?;
    Ok(input)
}

// _resolve_jwt_to_virtual_key, then _auto_register_jwt_mapping once the validated identity is in hand.
async fn prefetch(input: &mut JwtKeyResolutionStageInput) -> Result<(), StageFailure> {
    if input.managed_agent {
        return Err(credential_failure(managed_agent_denial()));
    }
    let services: &Services = &input.services;
    let lookup = LookupDependencies {
        settings: &input.settings,
        source: services.source.as_deref(),
        cache: &services.cache,
        identity: &services.identity,
    };
    let resolved = resolve_jwt_to_virtual_key(&input.claims, &lookup)
        .await
        .map_err(credential_failure)?;
    match resolved {
        Resolution::Pending(pending) => {
            let register = AutoRegisterDependencies {
                settings: &input.settings,
                source: services.source.as_deref(),
                cache: &services.cache,
                identity: &services.identity,
                keys: &services.keys,
                mappings: &services.mappings,
            };
            let registered = auto_register_jwt_mapping(&pending, &input.identity, &register)
                .await
                .map_err(credential_failure)?;
            input.resolution = Some(Resolution::Key(registered));
        }
        other => input.resolution = Some(other),
    }
    Ok(())
}

fn credential_failure(failure: AuthFailure) -> StageFailure {
    StageFailure::Credential(
        CredentialStage::JwtKeyResolution,
        Box::new(as_proxy_exception(&failure).exception().clone()),
    )
}

// the shared stage-input default answers this until the stage is filled; a rule without its handover keeps that answer
fn not_built() -> StageFailure {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: "betterlite does not run the jwt_key_resolution auth stage yet".to_owned(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    StageFailure::Credential(CredentialStage::JwtKeyResolution, Box::new(exception))
}
