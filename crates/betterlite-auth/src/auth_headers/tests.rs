#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::sections::auth_headers::{PassThroughAuth, PassThroughEndpoint, Settings};
use betterlite_config::sections::auth_user_lookup::RbacRole;
use betterlite_config::sections::jwt_settings::records::RoutingOverride;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use super::credential::{
    CheckedCredential, CredentialError, CredentialInput, HeaderContainer, Selection,
    check_pass_through, custom_key_header, get_api_key, select,
};
use super::decode::{DecodeError, MAX_CREDENTIAL_BYTES, TypedValue, decode_auth_headers};
use super::langfuse::langfuse_public_key;
use super::mode::{SelectedValidator, flags, rbac_role, select_mode};
use super::public_route::{normalize_public_auth_route, requires_auth_despite_public};
use crate::auth_errors::conversion::other_message_exception;
use crate::dev_auth_mode::AuthModeFlags;

fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (String::from(*name), String::from(*value)))
        .collect()
}

fn wire_bytes(document: &TypedValue) -> Vec<u8> {
    serde_json::to_vec(document).expect("the credential document serializes")
}

fn input<'input>(
    route: &'input str,
    map: &'input BTreeMap<String, String>,
) -> CredentialInput<'input> {
    CredentialInput {
        route,
        headers: map,
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: "",
    }
}

fn entry(path: Option<&str>, auth: PassThroughAuth) -> PassThroughEndpoint {
    PassThroughEndpoint {
        path: path.map(String::from),
        auth,
        headers: None,
        custom_auth_parser: None,
    }
}

fn user_key(path: &str, header_name: &str, auth: PassThroughAuth) -> PassThroughEndpoint {
    PassThroughEndpoint {
        path: Some(path.to_owned()),
        auth,
        headers: Some(headers(&[("litellm_user_api_key", header_name)])),
        custom_auth_parser: None,
    }
}

fn langfuse(path: &str, auth: PassThroughAuth) -> PassThroughEndpoint {
    PassThroughEndpoint {
        path: Some(path.to_owned()),
        auth,
        headers: None,
        custom_auth_parser: Some(String::from("langfuse")),
    }
}

fn api_key(request: &CredentialInput<'_>) -> Option<String> {
    get_api_key(request)
        .api_key
        .as_ref()
        .map(|value| value.expose_secret().to_owned())
}

fn passed_in_key(request: &CredentialInput<'_>) -> Option<String> {
    get_api_key(request)
        .passed_in_key
        .as_ref()
        .map(|value| value.expose_secret().to_owned())
}

fn exposed(value: &SecretString) -> String {
    value.expose_secret().to_owned()
}

fn checked_key(checked: CheckedCredential) -> Option<String> {
    match checked {
        CheckedCredential::Key(key) => key.as_ref().map(|value| value.expose_secret().to_owned()),
        CheckedCredential::Disabled => panic!("the pass-through check disabled authentication"),
    }
}

fn selected_key(selection: Selection) -> Option<String> {
    match selection {
        Selection::Credential(key) => key.as_ref().map(|value| value.expose_secret().to_owned()),
        Selection::Disabled => panic!("the selection disabled authentication"),
    }
}

fn padded(padding: usize) -> BTreeMap<String, String> {
    BTreeMap::from([(String::from("x-pad"), "a".repeat(padding))])
}

fn modes(jwt: bool, oauth2: bool, proxy: bool) -> AuthModeFlags {
    flags(&Settings {
        metrics_required: true,
        custom_key_header_name: None,
        enable_jwt_auth: jwt,
        enable_oauth2_auth: oauth2,
        enable_oauth2_proxy_auth: proxy,
        pass_through_endpoints: None,
    })
}

const JWT_HEADER: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9";

fn jwt_token(claims: &str) -> String {
    let payload = URL_SAFE_NO_PAD.encode(claims);
    format!("{JWT_HEADER}.{payload}.c2ln")
}

fn override_rule() -> RoutingOverride {
    serde_json::from_str(r#"{"iss": "https://issuer.example"}"#).expect("the rule parses")
}

#[test]
fn header_precedence_including_empty_strings() {
    let route = "/v1/chat/completions";

    // the custom header wins whenever it is present, even empty, and it parses permissively
    let map = headers(&[("x-litellm-api-key", ""), ("authorization", "Bearer auth")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&request).as_deref(), Some(""));

    let map = headers(&[
        ("x-litellm-api-key", "Bearer litellm"),
        ("authorization", "Bearer auth"),
    ]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("litellm"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("Bearer litellm"));

    let map = headers(&[("x-litellm-api-key", "raw-lite")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("raw-lite"));

    // a nonempty Authorization wins over the provider headers and parses strictly
    let map = headers(&[("authorization", "Bearer auth"), ("api-key", "azure")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("auth"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("Bearer auth"));

    // an unrecognized scheme parses to the empty key, and the original text is still the passed-in key
    let map = headers(&[("authorization", "Token abc")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&request).as_deref(), Some("Token abc"));

    // an empty Authorization is not a credential; the provider headers still answer
    let map = headers(&[("authorization", ""), ("api-key", "azure")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("azure"));

    // an empty Authorization alone returns the empty string rather than no key
    let map = headers(&[("authorization", "")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&request), None);

    // an empty provider header is a credential and beats the later provider headers
    let map = headers(&[("api-key", ""), ("x-api-key", "anthropic")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&request).as_deref(), Some(""));

    let map = headers(&[("x-api-key", "anthropic"), ("x-goog-api-key", "google")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("anthropic"));

    let map = headers(&[
        ("x-goog-api-key", "google"),
        ("ocp-apim-subscription-key", "apim"),
    ]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("google"));

    let map = headers(&[("ocp-apim-subscription-key", "apim")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request).as_deref(), Some("apim"));

    let map = headers(&[("x-litellm-key", "unrelated")]);
    let request = input(route, &map);
    assert_eq!(api_key(&request), None);
    assert_eq!(passed_in_key(&request), None);
}

#[rstest]
#[case::bearer("Bearer sk-abc", "sk-abc")]
#[case::lowercase_bearer("bearer sk-lower", "sk-lower")]
#[case::basic("Basic YWJj", "YWJj")]
#[case::aws_signature(
    "AWS4-HMAC-SHA256 Credential=Bearer sk-aws/2024-01-01/region/service/aws4_request, SignedHeaders=host, Signature=sig",
    "sk-aws"
)]
fn passed_in_key_keeps_original(#[case] raw: &str, #[case] parsed: &str) {
    let map = headers(&[("authorization", raw)]);
    let request = input("/v1/chat/completions", &map);
    assert_eq!(api_key(&request).as_deref(), Some(parsed));
    assert_eq!(passed_in_key(&request).as_deref(), Some(raw));

    // the custom header is permissive, so its raw text is both keys
    let map = headers(&[("x-litellm-api-key", "raw-key")]);
    let request = input("/v1/chat/completions", &map);
    assert_eq!(api_key(&request).as_deref(), Some("raw-key"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("raw-key"));

    let map = headers(&[("api-key", "azure-key")]);
    let request = input("/v1/chat/completions", &map);
    assert_eq!(api_key(&request).as_deref(), Some("azure-key"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("azure-key"));
}

#[test]
fn generate_content_query_only() {
    let map = BTreeMap::new();
    let mut request = input("/v1beta/models/gemini-pro:generateContent", &map);
    request.query_key = Some("q-key");
    assert_eq!(api_key(&request).as_deref(), Some("q-key"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("q-key"));

    let mut request = input("/v1beta/models/gemini-pro:streamGenerateContent", &map);
    request.query_key = Some("q-key");
    assert_eq!(api_key(&request).as_deref(), Some("q-key"));

    let mut elsewhere = input("/v1/chat/completions", &map);
    elsewhere.query_key = Some("q-key");
    assert_eq!(api_key(&elsewhere), None);

    let mut blank = input("/v1beta/models/gemini-pro:generateContent", &map);
    blank.query_key = Some("");
    assert_eq!(api_key(&blank), None);

    let map = headers(&[("authorization", "Bearer auth")]);
    let mut request = input("/v1beta/models/gemini-pro:generateContent", &map);
    request.query_key = Some("q-key");
    assert_eq!(api_key(&request).as_deref(), Some("auth"));
}

#[test]
fn duplicate_endpoint_last_match() {
    let map = headers(&[("x-first", "one"), ("x-second", "two")]);
    let entries = vec![
        user_key("/hook", "X-First", PassThroughAuth::Enforced),
        user_key("/hook", "x-second", PassThroughAuth::Enforced),
    ];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(api_key(&request).as_deref(), Some("two"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("two"));

    // the configured header name is lowercased before the request map is read
    let map = headers(&[("x-third", "three")]);
    let entries = vec![user_key("/hook", "X-Third", PassThroughAuth::Enforced)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(api_key(&request).as_deref(), Some("three"));

    // a declaration for another path leaves the credential alone
    let map = headers(&[("x-first", "one")]);
    let entries = vec![user_key("/elsewhere", "x-first", PassThroughAuth::Enforced)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(api_key(&request), None);

    // a matching declaration without headers leaves the earlier credential
    let map = headers(&[("authorization", "Bearer auth")]);
    let entries = vec![entry(Some("/hook"), PassThroughAuth::Enforced)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(api_key(&request).as_deref(), Some("auth"));
    assert_eq!(passed_in_key(&request).as_deref(), Some("Bearer auth"));

    // an empty header value overwrites the credential with the empty string
    let map = headers(&[("x-second", "")]);
    let entries = vec![user_key("/hook", "x-second", PassThroughAuth::Enforced)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(api_key(&request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&request).as_deref(), Some(""));
}

#[test]
fn mapped_prefix_root_and_empty_override() {
    let map = headers(&[
        ("litellm_user_api_key", "mapped-key"),
        ("authorization", "Bearer auth"),
    ]);
    let request = input("/bedrock/model/anthropic.claude-v2", &map);
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("mapped-key")
    );

    let mut rooted = input("/proxy/bedrock/model/anthropic.claude-v2", &map);
    rooted.server_root_path = "/proxy";
    assert_eq!(
        selected_key(select(&rooted).unwrap()).as_deref(),
        Some("mapped-key")
    );

    // a route outside the configured root is not normalized, so the mapped prefix never matches
    let mut outside = input("/bedrock/model/anthropic.claude-v2", &map);
    outside.server_root_path = "/proxy";
    assert_eq!(
        selected_key(select(&outside).unwrap()).as_deref(),
        Some("auth")
    );

    let mut root_slash = input("/bedrock/model", &map);
    root_slash.server_root_path = "/";
    assert_eq!(
        selected_key(select(&root_slash).unwrap()).as_deref(),
        Some("mapped-key")
    );

    // the prefix matches without a slash boundary, as the source's startswith does
    let mut boundary = input("/bedrockish/model", &map);
    boundary.server_root_path = "";
    assert_eq!(
        selected_key(select(&boundary).unwrap()).as_deref(),
        Some("mapped-key")
    );

    // a present but empty mapped header replaces the credential while the passed-in key stays
    let map = headers(&[
        ("litellm_user_api_key", ""),
        ("authorization", "Bearer auth"),
    ]);
    let request = input("/bedrock/model", &map);
    assert_eq!(selected_key(select(&request).unwrap()).as_deref(), Some(""));
    assert_eq!(passed_in_key(&request).as_deref(), Some("Bearer auth"));

    // without the mapped header the standard credential stands
    let map = headers(&[("authorization", "Bearer auth")]);
    let request = input("/bedrock/model", &map);
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("auth")
    );
}

#[test]
fn passthrough_auth_exact_true_default() {
    let map = headers(&[("authorization", "Bearer auth")]);

    // an absent declaration is enforced
    let entries = vec![entry(Some("/hook"), PassThroughAuth::Missing)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("auth")
    );

    // an explicit true is enforced
    let entries = vec![entry(Some("/hook"), PassThroughAuth::Enforced)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("auth")
    );

    // any value that is not exactly true disables authentication immediately
    let entries = vec![entry(Some("/hook"), PassThroughAuth::Disabled)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert!(matches!(select(&request).unwrap(), Selection::Disabled));

    // the disabled branch returns before a later langfuse declaration on the same path is parsed
    let entries = vec![
        entry(Some("/hook"), PassThroughAuth::Disabled),
        langfuse("/hook", PassThroughAuth::Enforced),
    ];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert!(matches!(select(&request).unwrap(), Selection::Disabled));

    // a disabled declaration for another path does not affect this route
    let entries = vec![entry(Some("/elsewhere"), PassThroughAuth::Disabled)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("auth")
    );

    // a declaration without a path matches the empty route, as endpoint.get("path", "") does
    let entries = vec![entry(None, PassThroughAuth::Disabled)];
    let mut request = input("", &map);
    request.pass_through_endpoints = Some(&entries);
    assert!(matches!(select(&request).unwrap(), Selection::Disabled));
}

#[rstest]
#[case::plain("dXNlcjpwYXNz", "user")]
#[case::basic_marker("Basic dXNlcjpwYXNz", "user")]
#[case::double_basic("Basic Basic dXNlcjpwYXNz", "user")]
#[case::surrounding_space(" dXNlcjpwYXNz ", "user")]
#[case::record_separators("\u{1c}dXNlcjpwYXNz\u{1f}", "user")]
#[case::non_breaking_space("\u{a0}dXNlcjpwYXNz", "user")]
#[case::padded_group("dXNlcjpwYXNzZA==", "user")]
#[case::single_letter("YQ==", "a")]
#[case::excess_padding("YQ===", "a")]
#[case::spaced_padding("Y Q = =", "a")]
#[case::empty("", "")]
#[case::first_colon("YTpiOmM=", "a")]
#[case::unpadded_abc("YWJj", "abc")]
#[case::padded_five("YWJjZGU=", "abcde")]
#[case::overpadded_five("YWJjZGU==", "abcde")]
fn langfuse_base64_colons_padding_and_invalid_utf8(
    #[case] credential: &str,
    #[case] public_key: &str,
) {
    assert_eq!(
        langfuse_public_key(credential).unwrap(),
        public_key,
        "{credential}"
    );

    assert!(matches!(
        langfuse_public_key("YQ"),
        Err(CredentialError::Base64Padding)
    ));
    assert!(matches!(
        langfuse_public_key("YWJjZGV"),
        Err(CredentialError::Base64Padding)
    ));
    let counted = langfuse_public_key("YWJjZ=").expect_err("a single trailing symbol is no quad");
    assert_eq!(
        counted.to_string(),
        "Invalid base64-encoded string: number of data characters (5) cannot be 1 more than a multiple of 4"
    );
    assert!(matches!(
        langfuse_public_key("/w=="),
        Err(CredentialError::Utf8)
    ));
    assert!(matches!(
        langfuse_public_key("\u{fc}n\u{ef}code"),
        Err(CredentialError::NonAscii)
    ));

    // through the request path: the declaration parses the Authorization credential
    let map = headers(&[("authorization", "Basic dXNlcjpwYXNz")]);
    let entries = vec![langfuse("/langfuse/hook", PassThroughAuth::Enforced)];
    let mut request = input("/langfuse/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("user")
    );

    // a malformed payload propagates instead of authenticating
    let map = headers(&[("authorization", "Basic YWJjZ=")]);
    let mut request = input("/langfuse/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert!(matches!(
        select(&request),
        Err(CredentialError::Base64Count(5))
    ));

    // a declaration without a credential fails before any parse
    let map = BTreeMap::new();
    let mut request = input("/langfuse/hook", &map);
    request.pass_through_endpoints = Some(&entries);
    assert!(matches!(
        select(&request),
        Err(CredentialError::LangfuseMissing)
    ));
}

#[test]
fn normal_headers_skip_dict_only_branch() {
    let map = headers(&[("x-hook", "hooked")]);
    let entries = vec![user_key("/hook", "x-hook", PassThroughAuth::Enforced)];
    let mut request = input("/hook", &map);
    request.pass_through_endpoints = Some(&entries);

    // a Starlette Headers request never reads this branch
    let checked = check_pass_through(
        &request,
        Some(SecretString::from(String::from("api"))),
        HeaderContainer::Headers(&map),
    )
    .unwrap();
    assert_eq!(checked_key(checked).as_deref(), Some("api"));

    // a plain dict request does
    let checked = check_pass_through(&request, None, HeaderContainer::Dict(&map)).unwrap();
    assert_eq!(checked_key(checked).as_deref(), Some("hooked"));

    // the dict lookup uses the configured name exactly
    let upper = headers(&[("X-Hook", "hooked")]);
    let entries = vec![user_key("/hook", "X-Hook", PassThroughAuth::Enforced)];
    let mut request = input("/hook", &upper);
    request.pass_through_endpoints = Some(&entries);
    let checked = check_pass_through(&request, None, HeaderContainer::Dict(&upper)).unwrap();
    assert_eq!(checked_key(checked).as_deref(), Some("hooked"));

    let lower = headers(&[("x-hook", "hooked")]);
    let checked = check_pass_through(&request, None, HeaderContainer::Dict(&lower)).unwrap();
    assert_eq!(checked_key(checked), None);
}

#[test]
fn custom_header_casefold_missing_empty_and_strict_parse() {
    let map = headers(&[("x-custom-key", "Bearer sk-abc")]);
    assert_eq!(exposed(&custom_key_header(&map, "X-Custom-Key")), "sk-abc");
    assert_eq!(exposed(&custom_key_header(&map, "x-custom-key")), "sk-abc");

    let missing = headers(&[("x-other", "raw")]);
    assert_eq!(exposed(&custom_key_header(&missing, "X-Custom-Key")), "");

    let empty = headers(&[("x-custom-key", "")]);
    assert_eq!(exposed(&custom_key_header(&empty, "X-Custom-Key")), "");

    // the custom header parses strictly: anything without a known scheme is the empty key
    let schema_less = headers(&[("x-custom-key", "raw-key")]);
    assert_eq!(
        exposed(&custom_key_header(&schema_less, "X-Custom-Key")),
        ""
    );

    let lowercase_basic = headers(&[("x-custom-key", "basic abc")]);
    assert_eq!(
        exposed(&custom_key_header(&lowercase_basic, "X-Custom-Key")),
        ""
    );

    let basic = headers(&[("x-custom-key", "Basic abc")]);
    assert_eq!(exposed(&custom_key_header(&basic, "X-Custom-Key")), "abc");

    let bearer = headers(&[("x-custom-key", "bearer abc")]);
    assert_eq!(exposed(&custom_key_header(&bearer, "X-Custom-Key")), "abc");

    // a configured name replaces the selected credential even when its header is absent
    let map = headers(&[("authorization", "Bearer auth")]);
    let mut request = input("/v1/chat/completions", &map);
    request.custom_key_header_name = Some("X-Custom-Key");
    assert_eq!(selected_key(select(&request).unwrap()).as_deref(), Some(""));

    let map = headers(&[
        ("authorization", "Bearer auth"),
        ("x-custom-key", "Bearer custom"),
    ]);
    let mut request = input("/v1/chat/completions", &map);
    request.custom_key_header_name = Some("X-Custom-Key");
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        Some("custom")
    );
}

#[rstest]
#[case::root("/", "/")]
#[case::exact("/metrics", "/metrics")]
#[case::one_slash("/metrics/", "/metrics")]
#[case::two_slashes("/metrics//", "/metrics")]
#[case::other_route("/v1/chat/", "/v1/chat")]
#[case::empty("", "")]
#[case::only_slashes("//", "")]
fn metrics_trailing_slashes_exact_false(#[case] route: &str, #[case] normalized: &str) {
    assert_eq!(normalize_public_auth_route(route), normalized, "{route}");

    assert!(requires_auth_despite_public("/metrics", true));
    assert!(requires_auth_despite_public("/metrics/", true));
    assert!(requires_auth_despite_public("/metrics//", true));
    assert!(!requires_auth_despite_public("/metrics", false));
    assert!(!requires_auth_despite_public("/metrics/", false));
    assert!(!requires_auth_despite_public("/v1/chat/completions", true));
    assert!(!requires_auth_despite_public("/", true));
}

#[test]
fn admin_scope_role_mapping() {
    assert_eq!(
        rbac_role("admin", &[String::from("admin")]),
        RbacRole::ProxyAdmin
    );
    assert_eq!(rbac_role("admin", &[]), RbacRole::Team);
    assert_eq!(rbac_role("admin", &[String::from("user")]), RbacRole::Team);
    assert_eq!(
        rbac_role("admin", &[String::from("administrator")]),
        RbacRole::Team
    );

    // the three config booleans become the mode flags the selector reads
    let settings = Settings {
        metrics_required: true,
        custom_key_header_name: None,
        enable_jwt_auth: true,
        enable_oauth2_auth: false,
        enable_oauth2_proxy_auth: true,
        pass_through_endpoints: None,
    };
    let built = flags(&settings);
    assert!(built.enable_jwt_auth.0);
    assert!(!built.enable_oauth2_auth.0);
    assert!(built.enable_oauth2_proxy_auth.0);
}

#[test]
fn mode_selection_records_the_validator() {
    let llm = "/v1/chat/completions";
    let info = "/key/info";
    let other = "/not-served";
    let key = "sk-plain-key";
    let unverified = jwt_token(r#"{"iss": "https://issuer.example"}"#);

    assert_eq!(
        select_mode(key, llm, modes(false, false, false), None),
        SelectedValidator::Key
    );
    assert_eq!(
        select_mode(&unverified, llm, modes(true, false, false), None),
        SelectedValidator::Jwt
    );
    assert_eq!(
        select_mode(key, llm, modes(true, false, false), None),
        SelectedValidator::Key
    );

    // global OAuth2 applies to non-JWT tokens on LLM and info routes only
    assert_eq!(
        select_mode(key, llm, modes(false, true, false), None),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        select_mode(key, info, modes(false, true, false), None),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        select_mode(key, other, modes(false, true, false), None),
        SelectedValidator::Key
    );

    // a JWT under enable_jwt_auth skips the global OAuth2 branch
    assert_eq!(
        select_mode(&unverified, llm, modes(true, true, false), None),
        SelectedValidator::Jwt
    );

    // the proxy switch wins over the plain key and comes before JWT
    assert_eq!(
        select_mode(key, other, modes(false, false, true), None),
        SelectedValidator::Oauth2Proxy
    );
    assert_eq!(
        select_mode(&unverified, llm, modes(true, false, true), None),
        SelectedValidator::Oauth2Proxy
    );

    // a matching override sends the JWT to OAuth2 on LLM and info routes only
    let rules = [override_rule()];
    assert_eq!(
        select_mode(&unverified, llm, modes(true, false, false), Some(&rules)),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        select_mode(&unverified, info, modes(true, false, false), Some(&rules)),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        select_mode(&unverified, other, modes(true, false, false), Some(&rules)),
        SelectedValidator::Jwt
    );

    // another issuer does not match, and the override is inert without the JWT switch
    let other_issuer = jwt_token(r#"{"iss": "https://other.example"}"#);
    assert_eq!(
        select_mode(&other_issuer, llm, modes(true, false, false), Some(&rules)),
        SelectedValidator::Jwt
    );
    assert_eq!(
        select_mode(&unverified, llm, modes(false, false, false), Some(&rules)),
        SelectedValidator::Key
    );
    assert_eq!(
        select_mode(&unverified, llm, modes(true, false, false), Some(&[])),
        SelectedValidator::Jwt
    );
}

#[test]
fn a_typed_document_defaults_to_metrics_required() {
    let document = decode_auth_headers(br#"{"route": "/v1/chat/completions"}"#).unwrap();
    assert_eq!(document.route, "/v1/chat/completions");
    assert!(document.metrics_required);
    assert!(document.headers.is_empty());
}

#[rstest]
#[case::missing_route("{}")]
#[case::unknown_field(r#"{"route": "/a", "unexpected": 1}"#)]
#[case::duplicate_route(r#"{"route": "/a", "route": "/b"}"#)]
#[case::truncated(r#"{"route": "/a""#)]
#[case::wrong_type(r#"{"route": 7}"#)]
#[case::not_json("not json")]
fn decoder_accepts_only_typed_documents(#[case] malformed: &str) {
    assert!(
        matches!(
            decode_auth_headers(malformed.as_bytes()),
            Err(DecodeError::Json(_))
        ),
        "{malformed}"
    );
}

#[test]
fn the_round_trip_keeps_every_selection_field() {
    // the round trip keeps every field the selection reads, including a policy failure the parser sees
    let document = TypedValue {
        route: String::from("/langfuse"),
        headers: headers(&[("authorization", "Basic YWJjZ=")]),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: Some(vec![langfuse("/langfuse", PassThroughAuth::Enforced)]),
        server_root_path: String::new(),
        metrics_required: true,
    };
    assert_eq!(
        decode_auth_headers(&wire_bytes(&document)).unwrap(),
        document
    );

    let document = TypedValue {
        route: String::from("/metrics"),
        headers: BTreeMap::new(),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: false,
    };
    assert_eq!(
        decode_auth_headers(&wire_bytes(&document)).unwrap(),
        document
    );

    // a declaration without auth is absent on the wire and still decodes as absent, not as disabled
    let document = TypedValue {
        route: String::from("/hook"),
        headers: BTreeMap::new(),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: Some(vec![entry(Some("/hook"), PassThroughAuth::Missing)]),
        server_root_path: String::new(),
        metrics_required: true,
    };
    assert_eq!(
        decode_auth_headers(&wire_bytes(&document)).unwrap(),
        document
    );
}

#[test]
fn native_new_otherwise_unbounded_byte_decoders_reject_over_1048576_bytes_or_jso() {
    let base = TypedValue {
        route: String::from("/v1/chat/completions"),
        headers: BTreeMap::new(),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: true,
    };
    let mut fitted = base;
    fitted.headers = padded(0_usize);
    let padding = MAX_CREDENTIAL_BYTES - wire_bytes(&fitted).len();
    fitted.headers = padded(padding);
    let encoded = wire_bytes(&fitted);
    assert_eq!(encoded.len(), MAX_CREDENTIAL_BYTES);
    assert_eq!(decode_auth_headers(&encoded).unwrap(), fitted);

    let mut oversized = fitted;
    oversized.headers = padded(padding + 1_usize);
    let rejected = decode_auth_headers(&wire_bytes(&oversized));
    assert!(matches!(
        rejected,
        Err(DecodeError::TooLarge { size, limit })
            if size == MAX_CREDENTIAL_BYTES + 1 && limit == MAX_CREDENTIAL_BYTES
    ));

    // the JSON parser bounds nesting, and a bracket run inside a credential header is plain text
    let nested = format!("{}{}", "[".repeat(200), "]".repeat(200));
    assert!(matches!(
        decode_auth_headers(nested.as_bytes()),
        Err(DecodeError::Json(_))
    ));
    let document = TypedValue {
        route: String::from("/a"),
        headers: BTreeMap::from([(String::from("x-deep"), nested)]),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: true,
    };
    let text = decode_auth_headers(&wire_bytes(&document))
        .expect("a header is a string, not a nested document");
    assert_eq!(text.route, "/a");
}

#[test]
fn credential_size_limit_rejects_without_echo() {
    let secret = "SECRET-CREDENTIAL";
    let credential = format!("Bearer {secret}{}", "x".repeat(MAX_CREDENTIAL_BYTES));
    let document = TypedValue {
        route: String::from("/v1/chat/completions"),
        headers: BTreeMap::from([(String::from("authorization"), credential)]),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: true,
    };
    let encoded = wire_bytes(&document);
    assert!(encoded.len() > MAX_CREDENTIAL_BYTES);

    let rejected = decode_auth_headers(&encoded).expect_err("the oversize document is refused");
    let exception = other_message_exception(&rejected.to_string());
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "401");
    assert_eq!(
        exception.message,
        format!(
            "Authentication Error, the credential document is {} bytes, over the {MAX_CREDENTIAL_BYTES}-byte limit",
            encoded.len()
        )
    );
    assert!(!exception.message.contains(secret));
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn capture() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        (logs, set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("the captured logs are UTF-8")
    }
}

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Logs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

#[test]
fn custom_header_logs_never_contain_header_values() {
    let found = {
        let map = headers(&[("x-custom-key", "Bearer super-secret-value-1234")]);
        let (logs, guard) = Logs::capture();
        let key = custom_key_header(&map, "X-Custom-Key");
        drop(guard);
        assert_eq!(exposed(&key), "super-secret-value-1234");
        logs.text()
    };
    assert!(found.contains("x-custom-key"));
    assert!(!found.contains("super-secret-value-1234"));
    assert!(!found.contains("Bearer super-secret"));

    let missing = {
        let empty = BTreeMap::new();
        let (logs, guard) = Logs::capture();
        let key = custom_key_header(&empty, "X-Custom-Key");
        drop(guard);
        assert_eq!(exposed(&key), "");
        logs.text()
    };
    assert!(missing.contains("x-custom-key"));

    // a configured header that is present but empty takes the missing branch, as the source's truthiness does
    let empty_value = {
        let map = headers(&[("x-custom-key", "")]);
        let (logs, guard) = Logs::capture();
        let key = custom_key_header(&map, "X-Custom-Key");
        drop(guard);
        assert_eq!(exposed(&key), "");
        logs.text()
    };
    assert!(empty_value.contains("no LiteLLM virtual key passed in the custom header"));
}

#[rstest]
fn replays_the_auth_headers_corpus(#[files("fuzz/corpus/auth_headers/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("the corpus seed is readable");
    drop(decode_auth_headers(&bytes));
}
