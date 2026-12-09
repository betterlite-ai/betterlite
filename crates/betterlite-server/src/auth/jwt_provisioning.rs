use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_provisioning::objects::ObjectReads;
use betterlite_auth::jwt_provisioning::{ProvisioningDeps, provision};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::jwt_provisioning::rule::{
    JwtProvisioningClaims, JwtProvisioningRule, JwtProvisioningStageInput,
};
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;
use crate::state::jwt_provisioning::Services;

pub mod rule;
mod tests;

pub struct JwtProvisioningStep;

impl CredentialStep for JwtProvisioningStep {
    const STAGE: CredentialStage = CredentialStage::JwtProvisioning;
    type Rule = JwtProvisioningRule;
    type Input = JwtProvisioningStageInput;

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
        let Some(handover) = request.extensions().get::<JwtProvisioningClaims>() else {
            return Err(not_built());
        };
        let Some(state) = request.extensions().get::<Arc<ServerState>>() else {
            return Err(not_built());
        };
        let Some(services) = state.jwt_provisioning.services() else {
            return Err(not_built());
        };
        Ok(StageInput::Credential(CredentialInput::JwtProvisioning(
            Box::new(JwtProvisioningStageInput {
                context,
                claims: handover.claims.clone(),
                claims_settings: handover.settings.clone(),
                trusted_issuers: handover.trusted_issuers.clone(),
                request: handover.request.clone(),
                settings: state.jwt_provisioning.settings.clone(),
                services,
                objects: None,
            }),
        )))
    }

    fn prefetched(
        mut input: Box<Self::Input>,
    ) -> Pin<Box<dyn Future<Output = Result<Box<Self::Input>, StageFailure>> + Send>> {
        Box::pin(async move {
            prefetch(&mut input).await?;
            Ok(input)
        })
    }

    // Provisioning writes the user, organization, membership and end-user rows; the caller's principal is unchanged.
    fn run_stage(input: &Self::Input) -> Result<AuthContext, StageFailure> {
        match input.objects {
            Some(_) => Ok(input.context.clone()),
            None => Err(StageFailure::Unhandled),
        }
    }
}

// authorize_jwt's provisioning half, ahead of dispatch because the writes hold no request borrow.
async fn prefetch(input: &mut JwtProvisioningStageInput) -> Result<(), StageFailure> {
    let services: &Services = &input.services;
    let claims = JwtClaims {
        claims: input.claims.clone(),
        settings: &input.claims_settings,
        trusted_issuers: &input.trusted_issuers,
    };
    let deps = ProvisioningDeps {
        settings: &input.settings,
        reads: ObjectReads {
            orgs: services.orgs.as_ref(),
            identity: services.identity.as_ref(),
            end_users: services.end_users.as_ref(),
        },
        writes: services.writes.as_ref(),
        cache: services.cache.as_ref(),
        database_connected: services.database_connected,
    };
    input.objects = Some(
        provision(&claims, &input.request, deps)
            .await
            .map_err(|error| credential_failure(error.into_proxy_exception()))?,
    );
    Ok(())
}

fn credential_failure(exception: ProxyException) -> StageFailure {
    StageFailure::Credential(CredentialStage::JwtProvisioning, Box::new(exception))
}

// the shared stage-input default answers this until the stage is filled; a rule without its handover, state or services keeps that answer
fn not_built() -> StageFailure {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: "betterlite does not run the jwt_provisioning auth stage yet".to_owned(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    StageFailure::Credential(CredentialStage::JwtProvisioning, Box::new(exception))
}
