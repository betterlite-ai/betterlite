#![cfg(test)]

use super::{HeaderInput, PreparedHeaders, ServerAuth, prepare_headers};
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::upstream_auth::Headers;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::future::pending;

fn server(fields: &str) -> MCPServer {
    serde_json::from_str(&format!(
        r#"{{"server_id":"one","name":"One","alias":"first","transport":"http",{fields}}}"#
    ))
    .unwrap()
}

fn headers(items: &[(&str, &str)]) -> Headers {
    items
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SecretString::from((*value).to_owned())))
        .collect()
}

fn assert_headers(actual: Option<Headers>, expected: Option<Headers>) {
    let expose = |values: Headers| {
        values
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(actual.map(expose), expected.map(expose));
}

#[rstest]
#[case::none("none", false)]
#[case::api_key("api_key", false)]
#[case::bearer("bearer_token", false)]
#[case::basic("basic", false)]
#[case::oauth("oauth2", false)]
#[case::exchange("oauth2_token_exchange", false)]
#[case::passthrough("true_passthrough", true)]
#[case::delegate("oauth_delegate", true)]
fn header_modes(#[case] mode: &str, #[case] forwarded: bool) {
    let target = server(&format!(r#""auth_type":"{mode}""#));
    let oauth = headers(&[("Authorization", "Bearer upstream")]);
    let raw = vec![("x-litellm-api-key".to_owned(), SecretString::from("proxy"))];
    let input = HeaderInput {
        per_server: None,
        fallback: None,
        oauth: Some(&oauth),
        raw: &raw,
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let result = prepare_headers(&target, &input, &mut context).unwrap();
    assert!(result.auth.is_none());
    assert!(!format!("{result:?}").contains("upstream"));
    assert_headers(
        result.extra,
        forwarded.then(|| headers(&[("Authorization", "Bearer upstream")])),
    );
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .headers()
            .len(),
        1
    );
}

#[test]
fn per_server_isolation() {
    let first = server(r#""auth_type":"api_key""#);
    let mut second = first.clone();
    second.fields.alias = Some("second".to_owned());
    let specific =
        ServerAuthHeaders::from([("first".to_owned(), headers(&[("X-Key", "one-secret")]))]);
    let fallback = SecretString::from("fallback-secret");
    let input = HeaderInput {
        per_server: Some(&specific),
        fallback: Some(&fallback),
        oauth: None,
        raw: &[],
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let mut context = McpContext::default();
    let result = prepare_headers(&first, &input, &mut context).unwrap();
    let Some(ServerAuth::Headers(values)) = result.auth else {
        panic!("expected server map")
    };
    assert_headers(Some(values), Some(headers(&[("X-Key", "one-secret")])));
    let other = prepare_headers(&second, &input, &mut context).unwrap();
    let Some(ServerAuth::Token(token)) = other.auth else {
        panic!("expected fallback")
    };
    assert_eq!(token.expose_secret(), "fallback-secret");
}

#[rstest]
#[case::single(false)]
#[case::fanout(true)]
fn fanout_cannot_recopy_auth(#[case] fanout: bool) {
    let target = server(
        r#""auth_type":"true_passthrough","extra_headers":["AUTHORIZATION","X-Trace","missing"]"#,
    );
    let mut other = target.clone();
    other.fields.server_id = "two".to_owned();
    let scope = if fanout {
        vec![other]
    } else {
        vec![target.clone()]
    };
    let oauth = headers(&[("Authorization", "Bearer from-oauth")]);
    let raw: Vec<_> = headers(&[
        ("authorization", "Bearer raw"),
        ("x-trace", "trace"),
        ("unlisted", "secret"),
    ])
    .into_iter()
    .collect();
    let input = HeaderInput {
        per_server: None,
        fallback: None,
        oauth: Some(&oauth),
        raw: &raw,
        auth: None,
        scope: Some(&scope),
        diagnostics: None,
    };
    let result = prepare_headers(&target, &input, &mut McpContext::default()).unwrap();
    let expected = if fanout {
        headers(&[("X-Trace", "trace")])
    } else {
        headers(&[
            ("Authorization", "Bearer from-oauth"),
            ("AUTHORIZATION", "Bearer raw"),
            ("X-Trace", "trace"),
        ])
    };
    assert_headers(result.extra, Some(expected));
}

#[rstest]
#[case::m2m(r#""auth_type":"oauth2","oauth2_flow":"client_credentials""#)]
#[case::exchange(r#""auth_type":"oauth2_token_exchange""#)]
#[case::migrated(r#""auth_type":"oauth2""#)]
fn protected_tokens_win(#[case] fields: &str) {
    let target = server(&format!(
        r#"{fields},"extra_headers":["Authorization","X-Trace"]"#
    ));
    let oauth = headers(&[("Authorization", "Bearer caller"), ("X-OAuth", "retained")]);
    let raw: Vec<_> = headers(&[("AUTHORIZATION", "Bearer raw"), ("x-trace", "trace")])
        .into_iter()
        .collect();
    let input = HeaderInput {
        per_server: None,
        fallback: None,
        oauth: Some(&oauth),
        raw: &raw,
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let result = prepare_headers(&target, &input, &mut McpContext::default()).unwrap();
    let mut expected = headers(&[("X-Trace", "trace")]);
    if fields == r#""auth_type":"oauth2""# {
        expected.extend(headers(&[("X-OAuth", "retained")]));
    }
    assert_headers(result.extra, Some(expected));
}

#[test]
fn missing_extra_headers_collapse() {
    let target = server(r#""auth_type":"none","extra_headers":["missing"]"#);
    let raw: Vec<_> = headers(&[("other", "value")]).into_iter().collect();
    let input = HeaderInput {
        per_server: None,
        fallback: None,
        oauth: None,
        raw: &raw,
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let PreparedHeaders { auth, extra } =
        prepare_headers(&target, &input, &mut McpContext::default()).unwrap();
    assert!(auth.is_none());
    assert!(extra.is_none());
}

#[tokio::test]
async fn initialize_instructions() {
    use super::initialize::{InitializeAccess, check_access, merge_instructions};
    use crate::mcp::ops_scoping::denial::{Denial, ErrorDetail};
    let mut first = server(r#""instructions":"  first text \n""#);
    let mut second = server(r#""server_name":"Second","instructions":"  ","spec_path":"ignored""#);
    second.fields.server_id = "two".to_owned();
    second.fields.alias = None;
    let cached = BTreeMap::from([("two".to_owned(), " upstream ".to_owned())]);
    assert_eq!(merge_instructions(&[], &cached), None);
    assert_eq!(
        merge_instructions(&[first.clone(), second.clone()], &cached).as_deref(),
        Some("first text")
    );
    second.fields.spec_path = None;
    assert_eq!(
        merge_instructions(&[first.clone(), second], &cached).as_deref(),
        Some("[first]\nfirst text\n\n---\n\n[Second]\nupstream")
    );
    first.fields.instructions = None;
    assert_eq!(merge_instructions(&[first], &cached), None);
    let denial = async {
        Denial::Forbidden {
            detail: ErrorDetail {
                error: "scoped denial".to_owned(),
            },
        }
    };
    let access = InitializeAccess {
        allowed: &[],
        has_api_key: true,
        requested: Some(&["first".to_owned()]),
    };
    assert_eq!(
        check_access(&access, denial).await.unwrap_err().to_string(),
        "ErrorDetail { error: \"scoped denial\" }"
    );
}

#[rstest]
#[case::anonymous(false, 0, true)]
#[case::allowed(true, 1, true)]
#[case::no_grants(true, 0, false)]
#[tokio::test]
async fn initialize_no_grants(
    #[case] has_api_key: bool,
    #[case] count: usize,
    #[case] passes: bool,
) {
    use super::initialize::{InitializeAccess, check_access};
    let allowed = vec![server(r#""auth_type":"none""#); count];
    let access = InitializeAccess {
        allowed: &allowed,
        has_api_key,
        requested: None,
    };
    let result = check_access(&access, pending()).await;
    if passes {
        result.unwrap();
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.status().as_u16(), 403);
        assert!(error.to_string().contains("object_permission.mcp_servers"));
    }
}

#[rstest]
#[case::missing(None, true, true, true, true)]
#[case::present(Some("Bearer subject"), true, true, true, false)]
#[case::other_requested(None, true, false, true, false)]
#[case::not_allowed(None, true, true, false, false)]
#[case::not_exchange(None, false, true, true, false)]
fn subject_challenge(
    #[case] token: Option<&str>,
    #[case] exchange: bool,
    #[case] requested: bool,
    #[case] allowed: bool,
    #[case] challenge: bool,
) {
    use super::subject::{SubjectError, SubjectScope, challenge_missing_subject};
    let target = server(if exchange {
        r#""auth_type":"oauth2_token_exchange""#
    } else {
        r#""auth_type":"none""#
    });
    let mut other = target.clone();
    other.fields.server_id = "other".to_owned();
    let permitted = if allowed {
        vec![target.clone()]
    } else {
        vec![]
    };
    let raw = token
        .map(|value| {
            vec![(
                "Authorization".to_owned(),
                SecretString::from(value.to_owned()),
            )]
        })
        .unwrap_or_default();
    let input = HeaderInput {
        per_server: None,
        fallback: None,
        oauth: None,
        raw: &raw,
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let scope = SubjectScope {
        server: Some(&target),
        requested: Some(if requested { &target } else { &other }),
        allowed: &permitted,
        root_path: "/edge",
        scalar_root_path: "",
    };
    let result = challenge_missing_subject(&scope, &input);
    if challenge {
        let SubjectError::Challenge(error) = result.unwrap_err() else {
            panic!("expected challenge")
        };
        assert_eq!(error.status_code, 401);
        assert_eq!(error.detail, "Unauthorized");
        assert_eq!(
            error.headers.get("www-authenticate").map(String::as_str),
            Some(
                "Bearer resource_metadata=\"/edge/.well-known/oauth-protected-resource/mcp/first\", error=\"invalid_token\", error_description=\"Missing or invalid subject token; authenticate with the IdP and retry\""
            )
        );
    } else {
        result.unwrap();
    }
}

mod credentials;
mod database;

#[test]
fn diagnostics_are_request_scoped() {
    let target = server(r#""auth_type":"none""#);
    let token = SecretString::from("never-log-this");
    let input = HeaderInput {
        per_server: None,
        fallback: Some(&token),
        oauth: None,
        raw: &[],
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    prepare_headers(&target, &input, &mut context).unwrap();
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .headers(),
        vec![(
            "x-mcp-debug-auth-resolution".to_owned(),
            "per-request-header".to_owned()
        )]
    );
    let mut other = McpContext::default();
    other.request_scope.insert(MCPAuthDiagnostics::default());
    assert_eq!(
        other
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .headers(),
        vec![(
            "x-mcp-debug-auth-resolution".to_owned(),
            "unresolved".to_owned()
        )]
    );
}

#[test]
fn delegated_oauth_preserves_extra() {
    let target = server(r#""auth_type":"oauth2","delegate_auth_to_upstream":true"#);
    let raw = vec![("x-litellm-api-key".to_owned(), SecretString::from("proxy"))];
    let oauth = headers(&[("Authorization", "Bearer upstream"), ("X-Other", "value")]);
    let specific = ServerAuthHeaders::from([("first".to_owned(), Headers::new())]);
    let fallback = SecretString::from("fallback");
    let input = HeaderInput {
        per_server: Some(&specific),
        fallback: Some(&fallback),
        oauth: Some(&oauth),
        raw: &raw,
        auth: None,
        scope: None,
        diagnostics: None,
    };
    let result = prepare_headers(&target, &input, &mut McpContext::default()).unwrap();
    let Some(ServerAuth::Headers(values)) = result.auth else {
        panic!("empty map must not fall back")
    };
    assert!(values.is_empty());
    assert_headers(result.extra, Some(oauth));
}
