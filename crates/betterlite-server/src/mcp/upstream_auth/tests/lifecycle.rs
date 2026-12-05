#![cfg(test)]
use super::super::failures::{
    AuthChallenge, materialize_auth_headers, spec_fail_closed, upstream_auth_failure,
    upstream_failure_suffix,
};
use super::super::stdio::build_stdio_env;
use super::{headers, server};
use crate::mcp::debug::preview::upstream::{BodyState, UpstreamFailure, UpstreamResponse};
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::credentials::{CredentialError, Request, ResolvedAuth};
use betterlite_mcp::faults::list_outcomes::{ListFailure, ListFailureKind, UpstreamResponseView};
use betterlite_redact::secret::Redactor;
use http::{HeaderMap, StatusCode};
use rstest::rstest;
use secrecy::ExposeSecret;
use std::collections::BTreeMap;

#[test]
fn stdio_templates() {
    let mut upstream = server(
        r#""env":{"FOUND":" ${X-Key} ","MISSING":"${X-No}","LITERAL":"  literal  ","LOWER":"${x-Key}","EMPTY":"${X-}","BRACE":"${X-Key}}","SUFFIX":"${X-Key}tail"}"#,
    );
    let raw = headers(&[("x-KEY", "value")]);
    assert!(build_stdio_env(&upstream, &raw).is_none());
    upstream.fields.transport = MCPTransport::Stdio;
    let result = build_stdio_env(&upstream, &raw).unwrap();
    assert_eq!(result.len(), 6);
    assert_eq!(result["FOUND"].expose_secret(), "value");
    assert_eq!(result["LITERAL"].expose_secret(), "  literal  ");
    assert_eq!(result["LOWER"].expose_secret(), "${x-Key}");
    assert_eq!(result["EMPTY"].expose_secret(), "${X-}");
    assert_eq!(result["BRACE"].expose_secret(), "${X-Key}}");
    assert_eq!(result["SUFFIX"].expose_secret(), "${X-Key}tail");
    upstream.fields.env = Some(BTreeMap::from([(
        String::from("ONLY"),
        String::from("${X-No}"),
    )]));
    assert!(build_stdio_env(&upstream, &raw).unwrap().is_empty());
    upstream.fields.env = Some(BTreeMap::new());
    assert!(build_stdio_env(&upstream, &raw).is_none());
    upstream.fields.env = None;
    assert!(build_stdio_env(&upstream, &raw).is_none());
}

#[test]
fn jag_fails_closed() {
    let error = spec_fail_closed(&server(r#""auth_type":"oauth2_id_jag""#)).unwrap_err();
    assert_eq!(error, CredError::Misconfigured("oauth2_id_jag requires token_exchange_endpoint, id_jag_resource_token_endpoint, client_id, and a client_secret or client_private_key; refusing to fall back to a static credential.".to_owned()));
    assert!(
        spec_fail_closed(&server(
            r#""auth_type":"oauth2","delegate_auth_to_upstream":true"#
        ))
        .unwrap()
        .is_none()
    );
    assert!(
        spec_fail_closed(&server(r#""auth_type":"none""#))
            .unwrap()
            .is_some()
    );
    assert!(spec_fail_closed(&server(r#""auth_type":"oauth2_id_jag","token_exchange_endpoint":"https://idp/token","id_jag_resource_token_endpoint":"https://resource/token","client_id":"client","client_secret":"secret""#)).unwrap().is_some());
}

struct Credential {
    name: Option<&'static str>,
    value: Option<&'static str>,
}
impl ResolvedAuth for Credential {
    fn authenticate(&self, mut request: Request) -> Result<Request, CredentialError> {
        if let Some(value) = self.value {
            request
                .headers
                .insert("x-token".to_owned(), value.to_owned());
        }
        Ok(request)
    }
    fn close(&self) {}
    fn header_name(&self) -> Option<&str> {
        self.name
    }
}

#[rstest]
#[case::named(Some("X-Token"), Some("value"), Some("value"))]
#[case::empty_value(Some("X-Token"), Some(""), None)]
#[case::missing_value(Some("X-Token"), None, None)]
#[case::unnamed(None, Some("value"), None)]
#[case::empty_name(Some(""), Some("value"), None)]
fn materializes(
    #[case] name: Option<&'static str>,
    #[case] value: Option<&'static str>,
    #[case] expected: Option<&str>,
) {
    let credential = Credential { name, value };
    let result = materialize_auth_headers(Some(&credential)).unwrap();
    assert_eq!(
        result
            .as_ref()
            .and_then(|values| values.get("X-Token"))
            .map(ExposeSecret::expose_secret),
        expected
    );
    assert!(materialize_auth_headers(None).unwrap().is_none());
}

struct Failure(Option<UpstreamResponse>);
impl UpstreamFailure for Failure {
    fn response(&self) -> Option<&UpstreamResponse> {
        self.0.as_ref()
    }
    fn cause(&self) -> Option<&dyn UpstreamFailure> {
        None
    }
}

#[test]
fn failure_details() {
    let redactor = Redactor::new(16).unwrap();
    assert_eq!(upstream_failure_suffix(&Failure(None), &redactor), "");
    let response = UpstreamResponse {
        status: StatusCode::FORBIDDEN,
        headers: HeaderMap::new(),
        body: BodyState::NotRead,
        request: None,
        captured: None,
    };
    assert_eq!(
        upstream_failure_suffix(&Failure(Some(response)), &redactor),
        "\n  upstream exchange: HTTP 403 | request unavailable"
    );
    let failure = ListFailure {
        kind: ListFailureKind::Other,
        responses: vec![
            UpstreamResponseView {
                status: 500,
                www_authenticate: None,
            },
            UpstreamResponseView {
                status: 401,
                www_authenticate: Some("Bearer realm=upstream".to_owned()),
            },
        ],
    };
    assert_eq!(
        upstream_auth_failure(&failure),
        Some(AuthChallenge {
            status: 401,
            www_authenticate: Some("Bearer realm=upstream".to_owned()),
        })
    );
}

#[rstest]
#[case::unrelated(500, None)]
#[case::unauthorized(401, Some(401))]
#[case::forbidden(403, Some(403))]
fn auth_challenge_selection(#[case] status: u16, #[case] expected: Option<u16>) {
    let mut failure = ListFailure {
        kind: ListFailureKind::Other,
        responses: vec![UpstreamResponseView {
            status,
            www_authenticate: None,
        }],
    };
    assert_eq!(
        upstream_auth_failure(&failure),
        expected.map(|code| AuthChallenge {
            status: code,
            www_authenticate: None,
        })
    );
    failure.responses.clear();
    assert!(upstream_auth_failure(&failure).is_none());
}
