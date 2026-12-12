use self::rule::{
    JwtTeamAuthorizationRule, JwtTeamAuthorizationStageInput, VerifiedIdentity, Work,
};
use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::stage_request::StageRequest;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;
use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};

pub(crate) mod execution;
pub mod rule;
mod tests;

pub struct JwtTeamAuthorizationStep;
impl CredentialStep for JwtTeamAuthorizationStep {
    const STAGE: CredentialStage = CredentialStage::JwtTeamAuthorization;
    type Rule = JwtTeamAuthorizationRule;
    type Input = JwtTeamAuthorizationStageInput;

    fn stage_input(
        request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let context = authenticated
            .cloned()
            .ok_or(AuthenticationFailure::Missing)?;
        if request.extensions().get::<Arc<Self::Rule>>().is_none() {
            return Ok(StageInput::Authenticated(Box::new(context)));
        }
        let work = work(request, body)?;
        Ok(StageInput::Credential(
            CredentialInput::JwtTeamAuthorization(Box::new(JwtTeamAuthorizationStageInput {
                context,
                work: Some(work),
                authorization: None,
            })),
        ))
    }
    fn prefetched(
        mut input: Box<Self::Input>,
    ) -> Pin<Box<dyn Future<Output = Result<Box<Self::Input>, StageFailure>> + Send>> {
        Box::pin(async move {
            let work = input.work.as_ref().ok_or_else(missing_stage_context)?;
            input.authorization = Some(execution::authorize_work(work).await.map_err(|error| {
                StageFailure::Credential(Self::STAGE, Box::new(error.into_proxy_exception()))
            })?);
            Ok(input)
        })
    }
    fn run_stage(input: &Self::Input) -> Result<AuthContext, StageFailure> {
        let authorized = input
            .authorization
            .as_ref()
            .ok_or_else(missing_stage_context)?;
        Ok(execution::project(&input.context, authorized))
    }
}

fn work(request: &Request<Body>, body: Option<&Bytes>) -> Result<Work, StageFailure> {
    let identity = request
        .extensions()
        .get::<VerifiedIdentity>()
        .ok_or_else(missing_stage_context)?
        .clone();
    let state = request
        .extensions()
        .get::<Arc<ServerState>>()
        .ok_or_else(missing_stage_context)?;
    let slot = &state.jwt_team_authorization;
    let services = slot
        .services
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .ok_or_else(missing_stage_context)?;
    // The early LLM rewrite buffered this body before the credential stages run.
    let buffered = body.cloned().or_else(|| {
        request
            .extensions()
            .get::<RequestBodyInput>()
            .map(|input| Bytes::copy_from_slice(&input.body))
    });
    Ok(Work {
        identity,
        services,
        settings: slot.settings.clone(),
        policy: slot.policy,
        request: request_facts(StageRequest::read(request, buffered.as_ref())),
        max_recurse_depth: slot.max_recurse_depth,
    })
}

fn request_facts(facts: StageRequest) -> RequestFacts {
    let requested_model = facts
        .body
        .get("model")
        .or_else(|| facts.query.get("model"))
        .and_then(|value| match value {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
    let headers = facts
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect();
    RequestFacts {
        route: facts.route,
        method: facts.method,
        headers,
        requested_model,
    }
}

fn missing_stage_context() -> StageFailure {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: String::from("JWT team authorization context is unavailable"),
        error_type: String::from("internal_server_error"),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    StageFailure::Credential(CredentialStage::JwtTeamAuthorization, Box::new(exception))
}
