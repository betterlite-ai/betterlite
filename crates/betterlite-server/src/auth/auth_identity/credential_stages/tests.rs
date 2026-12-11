#![cfg(test)]

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use secrecy::SecretString;

use super::{CredentialInput, CredentialStage, stage_input as credential_stage_input};
use crate::auth::auth_errors::{FailureContext, raised_exception};
use crate::auth::auth_identity::{
    AuthBackend, INSTALLED_STAGES, StageFailure, StageInput, dispatch, prefetch_stage,
};
use crate::auth::failures::stage_failure_response;
use crate::auth::jwt_key_resolution::rule::JwtKeyResolutionRule;
use crate::auth::jwt_provisioning::rule::JwtProvisioningRule;
use crate::auth::jwt_team_authorization::rule::{
    JwtTeamAuthorizationRule, JwtTeamAuthorizationStageInput,
};
use crate::auth_context::testing::{MASTER_TEXT, master_caller};
use crate::error_body::AuthenticationFailure;

#[test]
fn credential_stages_are_installed() {
    let stages = INSTALLED_STAGES;
    assert_eq!(stages.first(), Some(&AuthBackend::JwtKeys));
    assert_eq!(stages.get(1), Some(&AuthBackend::JwtVerification));
    let installed = stages
        .iter()
        .filter(|stage| matches!(**stage, AuthBackend::Credential(_)))
        .count();
    assert_eq!(installed, 5);
    let db_teams = stages
        .iter()
        .position(|stage| *stage == AuthBackend::JwtDbTeams)
        .unwrap();
    let lookup = stages
        .iter()
        .position(|stage| *stage == AuthBackend::AuthKeyLookup)
        .unwrap();
    let resolution = stages
        .iter()
        .position(|stage| *stage == AuthBackend::Credential(CredentialStage::JwtKeyResolution))
        .unwrap();
    let provisioning = stages
        .iter()
        .position(|stage| *stage == AuthBackend::Credential(CredentialStage::JwtProvisioning))
        .unwrap();
    let authorization = stages
        .iter()
        .position(|stage| *stage == AuthBackend::Credential(CredentialStage::JwtTeamAuthorization))
        .unwrap();
    assert!(db_teams < resolution);
    assert!(resolution < provisioning);
    assert!(provisioning < authorization);
    assert!(authorization < lookup);
}

#[rstest::rstest]
#[case::key_resolution(CredentialStage::JwtKeyResolution)]
#[case::provisioning(CredentialStage::JwtProvisioning)]
#[case::team_authorization(CredentialStage::JwtTeamAuthorization)]
#[tokio::test]
async fn unruled_stage_hands_on_the_caller(#[case] stage: CredentialStage) {
    let caller = master_caller();
    let request = Request::get("/v1/chat/completions")
        .body(Body::empty())
        .unwrap();
    let staged = credential_stage_input(stage, &request, Some(&caller), None).unwrap();
    assert!(matches!(&staged, StageInput::Authenticated(_)));
    let ready = prefetch_stage(staged).await.unwrap();
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let context = dispatch(AuthBackend::Credential(stage), &ready, &master).unwrap();
    assert_eq!(context.principal.subject, caller.principal.subject);
}

#[rstest::rstest]
#[case::backend_dispatch(CredentialStage::BackendDispatch)]
#[case::cached_sessions(CredentialStage::CachedSessions)]
#[tokio::test]
async fn slot_stage_hands_on_the_caller(#[case] stage: CredentialStage) {
    let caller = master_caller();
    let request = Request::get("/v1/chat/completions")
        .body(Body::empty())
        .unwrap();
    let staged = credential_stage_input(stage, &request, Some(&caller), None).unwrap();
    let StageInput::Credential(input) = &staged else {
        panic!("the slot builds its own credential input");
    };
    assert_eq!(input.stage(), stage);
    let ready = prefetch_stage(staged).await.unwrap();
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let context = dispatch(AuthBackend::Credential(stage), &ready, &master).unwrap();
    assert_eq!(context.principal.subject, caller.principal.subject);
}

#[rstest::rstest]
#[case::key_resolution(CredentialStage::JwtKeyResolution, "jwt_key_resolution")]
#[case::provisioning(CredentialStage::JwtProvisioning, "jwt_provisioning")]
#[case::team_authorization(CredentialStage::JwtTeamAuthorization, "jwt_team_authorization")]
#[tokio::test]
async fn ruled_stage_without_inputs_is_rejected(
    #[case] stage: CredentialStage,
    #[case] name: &str,
) {
    let mut request = Request::get("/v1/chat/completions")
        .body(Body::empty())
        .unwrap();
    match stage {
        CredentialStage::JwtKeyResolution => {
            request
                .extensions_mut()
                .insert(Arc::new(JwtKeyResolutionRule));
        }
        CredentialStage::JwtProvisioning => {
            request
                .extensions_mut()
                .insert(Arc::new(JwtProvisioningRule));
        }
        CredentialStage::JwtTeamAuthorization => {
            request
                .extensions_mut()
                .insert(Arc::new(JwtTeamAuthorizationRule));
        }
        CredentialStage::BackendDispatch | CredentialStage::CachedSessions => {
            panic!("the slot stages take no rule");
        }
    }
    let caller = master_caller();
    let failure = credential_stage_input(stage, &request, Some(&caller), None).unwrap_err();
    let context = FailureContext::of(&request, None);
    let response = context.respond(&failure, stage_failure_response).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("internal_server_error"), "{text}");
    assert!(text.contains(&missing_stage_message(stage, name)), "{text}");
    assert!(text.contains("\"code\":\"500\""), "{text}");
}

#[test]
fn missing_caller_is_missing() {
    let request = Request::get("/v1/chat/completions")
        .body(Body::empty())
        .unwrap();
    let failure =
        credential_stage_input(CredentialStage::JwtProvisioning, &request, None, None).unwrap_err();
    assert_eq!(
        stage_failure_response(&failure).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let StageFailure::Authentication(missing) = failure else {
        panic!("a stage without a caller answers Missing");
    };
    assert!(matches!(*missing, AuthenticationFailure::Missing));
}

#[test]
fn unprepared_authorization_is_rejected() {
    let input = CredentialInput::JwtTeamAuthorization(Box::new(JwtTeamAuthorizationStageInput {
        context: master_caller(),
        work: None,
        authorization: None,
    }));
    let staged = StageInput::Credential(input);
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let failure = dispatch(
        AuthBackend::Credential(CredentialStage::JwtTeamAuthorization),
        &staged,
        &master,
    )
    .unwrap_err();
    let StageFailure::Credential(stage, exception) = &failure else {
        panic!("an input without completed authorization is rejected");
    };
    assert_eq!(*stage, CredentialStage::JwtTeamAuthorization);
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert_eq!(
        exception.message,
        "JWT team authorization context is unavailable"
    );
}

#[test]
fn raised_exception_keeps_missing_context_answer() {
    let input = CredentialInput::JwtTeamAuthorization(Box::new(JwtTeamAuthorizationStageInput {
        context: master_caller(),
        work: None,
        authorization: None,
    }));
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let failure = dispatch(
        AuthBackend::Credential(CredentialStage::JwtTeamAuthorization),
        &StageInput::Credential(input),
        &master,
    )
    .unwrap_err();
    let exception = raised_exception(&failure).unwrap();
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert_eq!(
        exception.message,
        "JWT team authorization context is unavailable"
    );
}

#[test]
fn backend_check_hands_on_the_caller_only_where_listed() {
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let caller = master_caller();
    let subject = caller.principal.subject.clone();
    let input = StageInput::Authenticated(Box::new(caller));
    let forwarded = dispatch(
        AuthBackend::Credential(CredentialStage::CachedSessions),
        &input,
        &master,
    )
    .unwrap();
    assert_eq!(forwarded.principal.subject, subject);
    dispatch(AuthBackend::AuthRequestPolicy, &input, &master).unwrap_err();
}

fn missing_stage_message(stage: CredentialStage, name: &str) -> String {
    if stage == CredentialStage::JwtTeamAuthorization {
        String::from("JWT team authorization context is unavailable")
    } else {
        format!("does not run the {name} auth stage yet")
    }
}
