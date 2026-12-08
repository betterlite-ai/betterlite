#![cfg(test)]
use super::resolve_jwt_auth;
use crate::mcp::credential_write::tests::{METHOD, headers, jwt, key, subjects};
use crate::mcp::credential_write::{AuthRequest, JwtFault, JwtKeyMapping, ResolvedRequestAuth};
use rstest::rstest;
use secrecy::SecretString;
#[rstest]
#[case::disabled(false)]
#[case::enabled(true)]
#[tokio::test]
async fn identity_gate(#[case] enabled: bool) {
    let mut admission = jwt();
    admission.enabled = enabled;
    let request_headers = headers("a.b.c");
    let request = AuthRequest {
        headers: &request_headers,
        method: &METHOD,
        write_route: None,
    };
    let result = resolve_jwt_auth(
        &subjects("{}"),
        &admission,
        &SecretString::from("a.b.c"),
        request,
    )
    .await;
    assert_eq!(result.is_some(), enabled);
}
#[rstest]
#[case::active(r#"{"user_id":"user","token":"hash"}"#, true)]
#[case::blocked(r#"{"blocked":true}"#, false)]
#[tokio::test]
async fn mapped_key_activity(#[case] fields: &str, #[case] expected: bool) {
    let mut admission = jwt();
    admission.mapping = true;
    admission.mapped = Ok(JwtKeyMapping::Mapped(Box::new(key(fields))));
    let request_headers = headers("a.b.c");
    let request = AuthRequest {
        headers: &request_headers,
        method: &METHOD,
        write_route: None,
    };
    let result = resolve_jwt_auth(
        &subjects("{}"),
        &admission,
        &SecretString::from("a.b.c"),
        request,
    )
    .await;
    assert_eq!(
        matches!(result, Some(ResolvedRequestAuth::Key(_))),
        expected
    );
    assert_eq!(*admission.calls.lock().unwrap(), ["map"]);
}
#[rstest]
#[case::rejected(Ok(JwtKeyMapping::Rejected))]
#[case::fault(Err(JwtFault::Validation { kind: "signature".to_owned() }))]
#[tokio::test]
async fn mapping_refusal_stops_resolution(#[case] result: Result<JwtKeyMapping, JwtFault>) {
    let mut admission = jwt();
    admission.mapping = true;
    admission.mapped = result;
    let request_headers = headers("a.b.c");
    let request = AuthRequest {
        headers: &request_headers,
        method: &METHOD,
        write_route: None,
    };
    assert!(
        resolve_jwt_auth(
            &subjects("{}"),
            &admission,
            &SecretString::from("a.b.c"),
            request
        )
        .await
        .is_none()
    );
    assert_eq!(*admission.calls.lock().unwrap(), ["map"]);
}
#[rstest]
#[case::identity(None, "identity")]
#[case::authorize(Some("write-route"), "write-route")]
#[tokio::test]
async fn fallback_selects_route_and_gates_scim(#[case] route: Option<&str>, #[case] called: &str) {
    let mut admission = jwt();
    admission.mapping = true;
    let request_headers = headers("a.b.c");
    let request = AuthRequest {
        headers: &request_headers,
        method: &METHOD,
        write_route: route,
    };
    let active = subjects("{}");
    assert!(
        resolve_jwt_auth(&active, &admission, &SecretString::from("a.b.c"), request)
            .await
            .is_some()
    );
    assert_eq!(*admission.calls.lock().unwrap(), ["map", called]);
    admission.user = Some(
        serde_json::from_str(r#"{"user_id":"user","metadata":{"scim_active":false}}"#).unwrap(),
    );
    assert!(
        resolve_jwt_auth(&active, &admission, &SecretString::from("a.b.c"), request)
            .await
            .is_none()
    );
    admission.user = None;
    admission.fault = Some(JwtFault::Validation {
        kind: "signature".to_owned(),
    });
    assert!(
        resolve_jwt_auth(&active, &admission, &SecretString::from("a.b.c"), request)
            .await
            .is_none()
    );
}
#[tokio::test]
async fn mapped_owner_deactivation_revokes() {
    let mut active = subjects("{}");
    active.store.owner = Some(
        serde_json::from_str(r#"{"user_id":"user","metadata":{"scim_active":false}}"#).unwrap(),
    );
    let mut admission = jwt();
    admission.mapping = true;
    admission.mapped = Ok(JwtKeyMapping::Mapped(Box::new(key(
        r#"{"user_id":"user"}"#,
    ))));
    let request_headers = headers("a.b.c");
    let request = AuthRequest {
        headers: &request_headers,
        method: &METHOD,
        write_route: None,
    };
    assert!(
        resolve_jwt_auth(&active, &admission, &SecretString::from("a.b.c"), request)
            .await
            .is_none()
    );
}
