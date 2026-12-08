use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use super::{AuthContext, CarriedStageInput, StageFailure, StageInput};
use crate::auth::auth_backend_dispatch::BackendDispatchStep;
use crate::auth::auth_cached_sessions::CachedSessionsStep;
use crate::auth::jwt_key_resolution::JwtKeyResolutionStep;
use crate::auth::jwt_key_resolution::rule::JwtKeyResolutionStageInput;
use crate::auth::jwt_provisioning::JwtProvisioningStep;
use crate::auth::jwt_provisioning::rule::JwtProvisioningStageInput;
use crate::auth::jwt_team_authorization::JwtTeamAuthorizationStep;
use crate::auth::jwt_team_authorization::rule::JwtTeamAuthorizationStageInput;
use crate::error_body::AuthenticationFailure;

mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialStage {
    BackendDispatch,
    CachedSessions,
    JwtKeyResolution,
    JwtProvisioning,
    JwtTeamAuthorization,
}

impl CredentialStage {
    const fn name(self) -> &'static str {
        match self {
            Self::BackendDispatch => "backend_dispatch",
            Self::CachedSessions => "cached_sessions",
            Self::JwtKeyResolution => "jwt_key_resolution",
            Self::JwtProvisioning => "jwt_provisioning",
            Self::JwtTeamAuthorization => "jwt_team_authorization",
        }
    }
}

#[derive(Clone, Debug)]
pub enum CredentialInput {
    BackendDispatch(Box<CarriedStageInput>),
    CachedSessions(Box<CarriedStageInput>),
    JwtKeyResolution(Box<JwtKeyResolutionStageInput>),
    JwtProvisioning(Box<JwtProvisioningStageInput>),
    JwtTeamAuthorization(Box<JwtTeamAuthorizationStageInput>),
}

impl CredentialInput {
    pub(crate) const fn stage(&self) -> CredentialStage {
        match self {
            Self::BackendDispatch(_) => CredentialStage::BackendDispatch,
            Self::CachedSessions(_) => CredentialStage::CachedSessions,
            Self::JwtKeyResolution(_) => CredentialStage::JwtKeyResolution,
            Self::JwtProvisioning(_) => CredentialStage::JwtProvisioning,
            Self::JwtTeamAuthorization(_) => CredentialStage::JwtTeamAuthorization,
        }
    }
}

// a step answers Missing with no caller, stays inert until its rule is installed, and answers not built once it is
pub(crate) trait CredentialStep {
    const STAGE: CredentialStage;
    type Rule: Send + Sync + 'static;
    type Input: Send + 'static;

    fn stage_input(
        request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        _body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let Some(context) = authenticated else {
            return Err(StageFailure::from(AuthenticationFailure::Missing));
        };
        if request.extensions().get::<Arc<Self::Rule>>().is_some() {
            return Err(not_built(Self::STAGE));
        }
        Ok(StageInput::Authenticated(Box::new(context.clone())))
    }

    // a stage with no read step hands its input straight back, as prefetch_stage does
    fn prefetched(input: Box<Self::Input>) -> StepPrefetch<Self::Input> {
        Box::pin(ready(Ok(input)))
    }

    fn run_stage(_input: &Self::Input) -> Result<AuthContext, StageFailure> {
        Err(not_built(Self::STAGE))
    }
}

// the erased read future a step hands the stage loop
type StepPrefetch<Input> = Pin<Box<dyn Future<Output = Result<Box<Input>, StageFailure>> + Send>>;

fn not_built(stage: CredentialStage) -> StageFailure {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: format!(
            "betterlite does not run the {} auth stage yet",
            stage.name()
        ),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    StageFailure::Credential(stage, Box::new(exception))
}

#[rustfmt::skip] // every arm stays one line so the match does not read as its own copy
pub(crate) fn stage_input(
    stage: CredentialStage,
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    match stage {
        CredentialStage::BackendDispatch => BackendDispatchStep::stage_input(request, authenticated, body),
        CredentialStage::CachedSessions => CachedSessionsStep::stage_input(request, authenticated, body),
        CredentialStage::JwtKeyResolution => JwtKeyResolutionStep::stage_input(request, authenticated, body),
        CredentialStage::JwtProvisioning => JwtProvisioningStep::stage_input(request, authenticated, body),
        CredentialStage::JwtTeamAuthorization => JwtTeamAuthorizationStep::stage_input(request, authenticated, body),
    }
}

#[rustfmt::skip] // every arm stays one line so the match does not read as its own copy
pub(crate) async fn prefetched(input: CredentialInput) -> Result<StageInput, StageFailure> {
    match input {
        CredentialInput::BackendDispatch(inner) => BackendDispatchStep::prefetched(inner).await.map(|staged| StageInput::Credential(CredentialInput::BackendDispatch(staged))),
        CredentialInput::CachedSessions(inner) => CachedSessionsStep::prefetched(inner).await.map(|staged| StageInput::Credential(CredentialInput::CachedSessions(staged))),
        CredentialInput::JwtKeyResolution(inner) => JwtKeyResolutionStep::prefetched(inner).await.map(|staged| StageInput::Credential(CredentialInput::JwtKeyResolution(staged))),
        CredentialInput::JwtProvisioning(inner) => JwtProvisioningStep::prefetched(inner).await.map(|staged| StageInput::Credential(CredentialInput::JwtProvisioning(staged))),
        CredentialInput::JwtTeamAuthorization(inner) => JwtTeamAuthorizationStep::prefetched(inner).await.map(|staged| StageInput::Credential(CredentialInput::JwtTeamAuthorization(staged))),
    }
}

#[rustfmt::skip] // every arm stays one line so the match does not read as its own copy
pub(crate) fn run_stage(input: &CredentialInput) -> Result<AuthContext, StageFailure> {
    match input {
        CredentialInput::BackendDispatch(inner) => BackendDispatchStep::run_stage(inner),
        CredentialInput::CachedSessions(inner) => CachedSessionsStep::run_stage(inner),
        CredentialInput::JwtKeyResolution(inner) => JwtKeyResolutionStep::run_stage(inner),
        CredentialInput::JwtProvisioning(inner) => JwtProvisioningStep::run_stage(inner),
        CredentialInput::JwtTeamAuthorization(inner) => JwtTeamAuthorizationStep::run_stage(inner),
    }
}
