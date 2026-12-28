#![cfg(test)]

use super::{AuthValue, DetailCall, ServerAuth, detail, take_auth};
use betterlite_server_mcp::mcp::ops_auth::PreparedHeaders;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

#[rstest]
#[case::token(Some(ServerAuth::Token(SecretString::from("mcp"))), Some("mcp"))]
#[case::named(Some(ServerAuth::Headers(BTreeMap::from([("key".to_owned(), SecretString::from("named"))]))), Some("named"))]
#[case::none(None, None)]
fn discovery_credentials(#[case] auth: Option<ServerAuth>, #[case] expected: Option<&str>) {
    let server =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
    let mut call = DetailCall {
        server: &server,
        headers: PreparedHeaders {
            auth,
            extra: Some(BTreeMap::from([(
                "trace".to_owned(),
                SecretString::from("123"),
            )])),
        },
        auth: None,
        raw_headers: &[],
        client_ip: Some("192.0.2.1"),
    };
    let token = take_auth(&mut call);
    assert!(call.headers.auth.is_none());
    let request = detail(call, token.as_ref(), "/gateway");
    assert_eq!(request.caller.root_path, "/gateway");
    let secret = request.mcp_auth_header.map(|header| match header {
        AuthValue::Headers(map) => map.get("key").unwrap().expose_secret(),
        AuthValue::Text(value) => value.expose_secret(),
    });
    assert_eq!(secret, expected);
    assert_eq!(
        request.extra_headers.get("trace").unwrap().expose_secret(),
        "123"
    );
    assert_eq!(request.caller.client_ip, Some("192.0.2.1"));
    assert!(std::ptr::eq(request.server, &server));
}
