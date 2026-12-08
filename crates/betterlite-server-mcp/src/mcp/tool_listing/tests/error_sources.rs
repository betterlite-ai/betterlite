#![cfg(test)]
use super::super::error::{Failure, ListingError, map_failure};
use crate::mcp::upstream_client::ClientError;
use betterlite_guardrails::mcp_jwt_signer::incoming_token::IncomingTokenError;
use betterlite_guardrails::mcp_jwt_signer::sign_request::SignError;
use betterlite_guardrails::mcp_token_claims::ClaimError;
use betterlite_mcp::credential_contracts::errors::{CredError, Unauthorized};
use betterlite_mcp::faults::list_outcomes::ListCarrier;
use betterlite_mcp::wire_compat::errors::HttpException;
use rstest::rstest;
use std::collections::BTreeMap;

fn credential_failure(status: u16) -> Failure {
    Failure::Client(ClientError::Credential {
        response: HttpException {
            status_code: status,
            detail: "reauthenticate".to_owned(),
            headers: BTreeMap::from([("WWW-Authenticate".to_owned(), "Bearer step-up".to_owned())]),
        },
        source: Box::new(CredError::Unauthorized(Unauthorized {
            detail: "reauthenticate".to_owned(),
            www_authenticate: Some("Bearer step-up".to_owned()),
            body: None,
            claims: None,
        })),
    })
}

#[rstest]
#[case::credential_401(credential_failure(401), 401, Some("Bearer step-up"))]
#[case::credential_403(credential_failure(403), 403, Some("Bearer step-up"))]
#[case::signer_401(Failure::Sign(SignError::Verification { source: IncomingTokenError::NotYetValid }), 401, None)]
#[case::signer_403(Failure::Sign(SignError::Claims(ClaimError::MissingRequiredClaims { missing: vec!["sub".to_owned()] })), 403, None)]
fn build_time_auth_relay(
    #[case] source: Failure,
    #[case] status: u16,
    #[case] challenge: Option<&str>,
    #[values(false, true)] bridge: bool,
) {
    let ListingError::Failed { carrier, .. } = map_failure(source, "configured", bridge);
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: status,
            www_authenticate: if bridge {
                None
            } else {
                challenge.map(str::to_owned)
            },
            server_name: "configured".to_owned(),
        }
    );
}
