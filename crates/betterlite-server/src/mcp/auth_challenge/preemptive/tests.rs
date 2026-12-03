#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use betterlite_mcp::server_record::OAuth2Flow;
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::SecretString;

use super::{
    PreemptiveInput, passthrough_metadata_url, passthrough_www_authenticate, preemptive_challenge,
};
use crate::mcp::auth_challenge::probe::ProbeAnswer;
use crate::mcp::auth_challenge::tests::{
    FakePorts, assert_calls, assert_challenge, auth, forwarded_headers, port_error, scope, server,
    view,
};

fn input<'request>(
    headers: &'request HeaderMap,
    names: &'request [String],
) -> PreemptiveInput<'request> {
    PreemptiveInput {
        view: view(headers),
        scope: scope(names),
        oauth2_headers: None,
        server_auth_headers: None,
        allowed_server_ids: None,
        raw_headers: None,
    }
}

#[rstest]
#[case::server_first("/test-one/mcp/tools", "/test-one/mcp")]
#[case::mcp_first("/mcp/test-one", "/mcp/test-one")]
#[case::aggregate("/mcp", "/mcp/test-one")]
fn metadata_routes(#[case] route: &str, #[case] tail: &str) {
    let headers = HeaderMap::new();
    let mut request = view(&headers);
    request.route_path = route;
    let expected =
        format!("https://test-gateway.test/.well-known/oauth-protected-resource/test-root{tail}");
    assert_eq!(passthrough_metadata_url(&request, "test-one"), expected);
    assert_eq!(
        passthrough_www_authenticate(&request, "test-one", false),
        format!("Bearer resource_metadata=\"{expected}\"")
    );
    assert_eq!(
        passthrough_www_authenticate(&request, "test-one", true),
        format!("Bearer error=\"invalid_token\", resource_metadata=\"{expected}\"")
    );
}

#[rstest]
#[case::empty("")]
#[case::slash("/")]
fn no_root_suffix(#[case] root: &str) {
    let headers = HeaderMap::new();
    let mut request = view(&headers);
    request.root_path = root;
    assert_eq!(
        passthrough_metadata_url(&request, "test-one"),
        "https://test-gateway.test/.well-known/oauth-protected-resource/mcp/test-one"
    );
}

#[rstest]
#[case::stamped(true)]
#[case::excluded(false)]
#[tokio::test]
async fn skips_before_discovery(#[case] stamped: bool) {
    let mut ports = FakePorts::for_servers(Vec::new());
    let mut target = server("test-one", "oauth2");
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned()];
    let excluded = BTreeSet::new();
    let mut request = input(&headers, &names);
    if stamped {
        target.fields.oauth2_flow = Some(OAuth2Flow::ClientCredentials);
    } else {
        request.allowed_server_ids = Some(&excluded);
    }
    ports.servers.push(target);
    ports.fail = Some("discover");
    preemptive_challenge(&ports, &request).await.unwrap();
    assert_calls(&ports, &["lookup:test-one"]);
}

#[rstest]
#[case::empty(&[])]
#[case::unknown(&["test-missing"])]
#[tokio::test]
async fn skips_unknown_and_empty(#[case] targets: &[&str]) {
    let ports = FakePorts::for_servers(Vec::new());
    let headers = HeaderMap::new();
    let names: Vec<String> = targets.iter().map(|name| (*name).to_owned()).collect();
    preemptive_challenge(&ports, &input(&headers, &names))
        .await
        .unwrap();
    assert_eq!(ports.calls.lock().unwrap().len(), targets.len());
}

#[tokio::test]
async fn discovered_credentials_skip() {
    let mut ports = FakePorts::for_servers(vec![server("test-one", "oauth2")]);
    let mut discovered = server("test-one", "oauth2");
    discovered.fields.token_url = Some("https://test-idp.test/token".to_owned());
    discovered.fields.client_id = Some("test-client".to_owned());
    discovered.fields.client_secret = Some(serde_json::from_str("\"test-secret\"").unwrap());
    ports.discovered = Some(discovered);
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned()];
    preemptive_challenge(&ports, &input(&headers, &names))
        .await
        .unwrap();
    assert_calls(&ports, &["lookup:test-one", "discover:test-one-id"]);
}

#[rstest]
#[case::mcp_first("/mcp/test-one/extra", "/mcp/test-one", true)]
#[case::server_first("/test-one/mcp", "/test-one", true)]
#[case::aggregate("/mcp", "/test-one", true)]
#[case::anonymous("/mcp/test-one", "/mcp/test-one", false)]
#[tokio::test]
async fn managed_ignores_bearer(
    #[case] route: &str,
    #[case] suffix: &str,
    #[case] authenticated: bool,
) {
    let ports = FakePorts::for_servers(vec![server("test-one", "oauth2")]);
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned(), "test-two".to_owned()];
    let bearer = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer test-token"),
    )]);
    let caller = auth();
    let included = BTreeSet::from(["test-one-id".to_owned()]);
    let mut request = input(&headers, &names);
    request.allowed_server_ids = Some(&included);
    request.oauth2_headers = Some(&bearer);
    request.scope.auth = authenticated.then_some(&caller);
    request.view.route_path = route;
    let error = preemptive_challenge(&ports, &request).await.unwrap_err();
    assert_challenge(
        &error,
        &format!(
            "Bearer authorization_uri=\"https://test-gateway.test/.well-known/oauth-authorization-server/test-root{suffix}\""
        ),
    );
    assert_calls(
        &ports,
        &[
            "lookup:test-one",
            "discover:test-one-id",
            "token:test-one-id",
        ],
    );
}

#[rstest]
#[case::stored(true)]
#[case::admitted(false)]
#[tokio::test]
async fn managed_user_token(#[case] stored: bool) {
    let mut ports = FakePorts::for_servers(vec![server("test-one", "oauth2")]);
    ports.stored_token = stored;
    let mut caller = auth();
    caller.extra.mcp_access.mcp_admitted_user_subject = true;
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned()];
    let mut request = input(&headers, &names);
    request.scope.auth = Some(&caller);
    let result = preemptive_challenge(&ports, &request).await;
    if stored {
        result.unwrap();
    } else {
        assert_challenge(
            &result.unwrap_err(),
            "Bearer resource_metadata=\"https://test-gateway.test/.well-known/oauth-protected-resource/test-root/mcp/test-one\"",
        );
    }
    assert_calls(
        &ports,
        &[
            "lookup:test-one",
            "discover:test-one-id",
            "token:test-one-id",
        ],
    );
}

#[rstest]
#[case::absent(None, false)]
#[case::present(Some(true), true)]
#[case::empty_map(Some(false), true)]
#[tokio::test]
async fn oauth_delegate_is_terminal(#[case] credential: Option<bool>, #[case] admitted: bool) {
    let mut ports = FakePorts::for_servers(Vec::new());
    let mut target = server("test-one", "oauth2");
    target.fields.delegate_auth_to_upstream = true;
    ports.servers.push(target);
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned()];
    let bearer = credential.map(|present| {
        if present {
            BTreeMap::from([(
                "Authorization".to_owned(),
                SecretString::from("Bearer test-token"),
            )])
        } else {
            BTreeMap::new()
        }
    });
    let mut request = input(&headers, &names);
    request.oauth2_headers = bearer.as_ref();
    let result = preemptive_challenge(&ports, &request).await;
    if admitted {
        result.unwrap();
    } else {
        assert_challenge(
            &result.unwrap_err(),
            "Bearer resource_metadata=\"https://test-gateway.test/.well-known/oauth-protected-resource/test-root/mcp/test-one\"",
        );
    }
    assert_calls(&ports, &["lookup:test-one", "discover:test-one-id"]);
}

#[tokio::test]
async fn exchange_missing_token() {
    let ports = FakePorts::for_servers(vec![server("test-one", "oauth2_token_exchange")]);
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned(), "test-two".to_owned()];
    assert_eq!(
        preemptive_challenge(&ports, &input(&headers, &names)).await,
        Err(port_error())
    );
    assert_calls(
        &ports,
        &[
            "lookup:test-one",
            "discover:test-one-id",
            "exchange:test-one-id",
        ],
    );
}

#[rstest]
#[case::allowed_single(1, &["test-one"], true)]
#[case::denied_single(1, &["test-denied"], false)]
#[case::aggregate(2, &["test-one"], false)]
#[tokio::test]
async fn preflight_scope(#[case] count: usize, #[case] allowed: &[&str], #[case] fails: bool) {
    let mut ports = FakePorts::for_servers(vec![server("test-one", "oauth2_token_exchange")]);
    ports.allowed = allowed.iter().map(|name| server(name, "none")).collect();
    ports.fail = Some("preflight");
    let mut headers = HeaderMap::new();
    headers.insert("x-test-raw", HeaderValue::from_static("test-raw"));
    let names = vec!["test-one".to_owned(); count];
    let bearer = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer test-token"),
    )]);
    let caller = auth();
    let mut request = input(&headers, &names);
    request.oauth2_headers = Some(&bearer);
    request.raw_headers = Some(&headers);
    request.scope.auth = Some(&caller);
    let result = preemptive_challenge(&ports, &request).await;
    if fails {
        assert_eq!(result, Err(port_error()));
    } else {
        result.unwrap();
    }
    assert_eq!(
        ports
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("preflight:")),
        fails
    );
}

#[rstest]
#[case::lookup("lookup", "oauth2")]
#[case::discovery("discover", "oauth2")]
#[case::token("token", "oauth2")]
#[case::allowed("allowed", "none")]
#[tokio::test]
async fn errors_propagate(#[case] stage: &'static str, #[case] mode: &str) {
    let mut ports = FakePorts::for_servers(vec![server("test-one", mode)]);
    ports.fail = Some(stage);
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned()];
    assert_eq!(
        preemptive_challenge(&ports, &input(&headers, &names)).await,
        Err(port_error())
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Credential {
    Absent,
    Forwarded,
    PerServer,
}

#[rstest]
#[case::passthrough_missing("none", Credential::Absent, 1, false)]
#[case::passthrough_top("none", Credential::Forwarded, 1, true)]
#[case::passthrough_per_server("none", Credential::PerServer, 1, true)]
#[case::passthrough_aggregate("none", Credential::Absent, 2, false)]
#[case::delegate_missing("oauth_delegate", Credential::Absent, 1, false)]
#[case::delegate_forwarded("oauth_delegate", Credential::Forwarded, 1, true)]
#[case::delegate_per_server("oauth_delegate", Credential::PerServer, 1, true)]
#[case::delegate_aggregate("oauth_delegate", Credential::Absent, 2, true)]
#[case::true_missing("true_passthrough", Credential::Absent, 1, false)]
#[case::true_authorization("true_passthrough", Credential::Forwarded, 1, true)]
#[case::true_per_server("true_passthrough", Credential::PerServer, 1, true)]
#[case::true_aggregate("true_passthrough", Credential::Absent, 2, true)]
#[tokio::test]
async fn forwarded_modes(
    #[case] mode: &str,
    #[case] credential: Credential,
    #[case] count: usize,
    #[case] admitted: bool,
) {
    let mut target = server("test-one", mode);
    target.fields.oauth_passthrough = true;
    target.fields.extra_headers = Some(vec!["Authorization".to_owned()]);
    target.fields.dcr_bridge = Credential::Forwarded;
    let mut ports = FakePorts::for_servers(vec![target.clone()]);
    ports.allowed.push(target);
    let names = vec!["test-one".to_owned(); count];
    let headers = if credential == Credential::Forwarded {
        forwarded_headers()
    } else {
        HeaderMap::new()
    };
    let bearer = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer test-token"),
    )]);
    let per_headers = BTreeMap::from([("test-one".to_owned(), bearer.clone())]);
    let mut request = input(&headers, &names);
    request.oauth2_headers = (credential == Credential::Forwarded).then_some(&bearer);
    request.server_auth_headers = (credential == Credential::PerServer).then_some(&per_headers);
    let result = preemptive_challenge(&ports, &request).await;
    if admitted {
        result.unwrap();
    } else {
        assert_challenge(
            &result.unwrap_err(),
            "Bearer resource_metadata=\"https://test-gateway.test/.well-known/oauth-protected-resource/test-root/mcp/test-one\"",
        );
    }
}

#[rstest]
#[case::challenge(401, Some("Basic realm=\"test-upstream\""), true)]
#[case::no_challenge(401, None, false)]
#[case::empty_challenge(401, Some(""), true)]
#[case::forbidden(403, Some("test-ignored"), false)]
#[case::ok(200, Some("test-ignored"), false)]
#[tokio::test]
async fn true_probe_response(
    #[case] status: u16,
    #[case] challenge: Option<&str>,
    #[case] refused: bool,
) {
    let mut ports = FakePorts::for_servers(vec![server("test-one", "true_passthrough")]);
    ports.answers.insert(
        "https://test-one.test/mcp".to_owned(),
        ProbeAnswer {
            status,
            www_authenticate: challenge.map(str::to_owned),
        },
    );
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned()];
    let result = preemptive_challenge(&ports, &input(&headers, &names)).await;
    if refused {
        assert_challenge(&result.unwrap_err(), challenge.unwrap());
    } else {
        result.unwrap();
    }
    assert_calls(
        &ports,
        &[
            "lookup:test-one",
            "discover:test-one-id",
            "allowed:test-one",
            "probe:https://test-one.test/mcp",
        ],
    );
}

#[rstest]
#[case::delegate("oauth_delegate", "Bearer test-token", false)]
#[case::true_bearer("true_passthrough", "Bearer test-token", true)]
#[case::true_empty("true_passthrough", "", true)]
#[tokio::test]
async fn unforwarded_header(#[case] mode: &str, #[case] value: &str, #[case] admitted: bool) {
    let ports = FakePorts::for_servers(vec![server("test-one", mode)]);
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_str(value).unwrap());
    let names = ["test-one".to_owned()];
    let result = preemptive_challenge(&ports, &input(&headers, &names)).await;
    if admitted {
        result.unwrap();
    } else {
        assert_challenge(
            &result.unwrap_err(),
            "Bearer resource_metadata=\"https://test-gateway.test/.well-known/oauth-protected-resource/test-root/mcp/test-one\"",
        );
    }
}

#[tokio::test]
async fn skips_then_challenges_in_order() {
    let mut first = server("test-one", "oauth2");
    first.fields.oauth2_flow = Some(OAuth2Flow::ClientCredentials);
    let ports = FakePorts::for_servers(vec![first, server("test-two", "oauth2")]);
    let headers = HeaderMap::new();
    let names = ["test-one".to_owned(), "test-two".to_owned()];
    let error = preemptive_challenge(&ports, &input(&headers, &names))
        .await
        .unwrap_err();
    assert_challenge(
        &error,
        "Bearer authorization_uri=\"https://test-gateway.test/.well-known/oauth-authorization-server/test-root/test-two\"",
    );
    assert_calls(
        &ports,
        &[
            "lookup:test-one",
            "lookup:test-two",
            "discover:test-two-id",
            "token:test-two-id",
        ],
    );
}
