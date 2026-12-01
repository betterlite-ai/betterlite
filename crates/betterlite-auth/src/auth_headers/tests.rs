#![cfg(test)]

mod wire;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::sections::auth_headers::{
    AuthSwitch, PassThroughAuth, PassThroughEndpoint, Settings,
};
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
use super::langfuse::langfuse_public_key;
use super::mode::{SelectedValidator, flags, rbac_role, select_mode};
use super::public_route::{normalize_public_auth_route, requires_auth_despite_public};
use crate::dev_auth_mode::AuthModeFlags;

fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (String::from(*name), String::from(*value)))
        .collect()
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

fn modes(enabled: [bool; 3]) -> AuthModeFlags {
    let [jwt, oauth2, proxy] = enabled;
    flags(&Settings {
        metrics_required: true,
        custom_key_header_name: None,
        enable_jwt_auth: AuthSwitch(jwt),
        enable_oauth2_auth: AuthSwitch(oauth2),
        enable_oauth2_proxy_auth: AuthSwitch(proxy),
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

fn assert_keys(request: &CredentialInput<'_>, key: Option<&str>, passed_in: Option<&str>) {
    assert_eq!(api_key(request).as_deref(), key);
    assert_eq!(passed_in_key(request).as_deref(), passed_in);
}

#[test]
fn header_precedence_including_empty_strings() {
    let route = "/v1/chat/completions";

    // the custom header wins whenever it is present, even empty, and it parses permissively
    let custom_empty = headers(&[("x-litellm-api-key", ""), ("authorization", "Bearer auth")]);
    assert_keys(&input(route, &custom_empty), Some(""), Some(""));

    let custom_bearer = headers(&[
        ("x-litellm-api-key", "Bearer litellm"),
        ("authorization", "Bearer auth"),
    ]);
    assert_keys(
        &input(route, &custom_bearer),
        Some("litellm"),
        Some("Bearer litellm"),
    );

    let custom_raw = headers(&[("x-litellm-api-key", "raw-lite")]);
    assert_keys(
        &input(route, &custom_raw),
        Some("raw-lite"),
        Some("raw-lite"),
    );

    // a nonempty Authorization wins over the provider headers and parses strictly
    let authorized = headers(&[("authorization", "Bearer auth"), ("api-key", "azure")]);
    assert_keys(
        &input(route, &authorized),
        Some("auth"),
        Some("Bearer auth"),
    );

    // an unrecognized scheme parses to the empty key, and the original text is still the passed-in key
    let token_scheme = headers(&[("authorization", "Token abc")]);
    assert_keys(&input(route, &token_scheme), Some(""), Some("Token abc"));

    // an empty Authorization is not a credential; the provider headers still answer
    let empty_auth_provider = headers(&[("authorization", ""), ("api-key", "azure")]);
    assert_keys(
        &input(route, &empty_auth_provider),
        Some("azure"),
        Some("azure"),
    );

    // an empty Authorization alone returns the empty string rather than no key
    let empty_auth = headers(&[("authorization", "")]);
    assert_keys(&input(route, &empty_auth), Some(""), None);
}

#[test]
fn provider_header_precedence() {
    let route = "/v1/chat/completions";

    // an empty provider header is a credential and beats the later provider headers
    let empty_provider = headers(&[("api-key", ""), ("x-api-key", "anthropic")]);
    let empty_provider_request = input(route, &empty_provider);
    assert_eq!(api_key(&empty_provider_request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&empty_provider_request).as_deref(), Some(""));

    let anthropic_google = headers(&[("x-api-key", "anthropic"), ("x-goog-api-key", "google")]);
    let anthropic_google_request = input(route, &anthropic_google);
    assert_eq!(
        api_key(&anthropic_google_request).as_deref(),
        Some("anthropic")
    );

    let google_apim = headers(&[
        ("x-goog-api-key", "google"),
        ("ocp-apim-subscription-key", "apim"),
    ]);
    let google_apim_request = input(route, &google_apim);
    assert_eq!(api_key(&google_apim_request).as_deref(), Some("google"));

    let apim_only = headers(&[("ocp-apim-subscription-key", "apim")]);
    let apim_only_request = input(route, &apim_only);
    assert_eq!(api_key(&apim_only_request).as_deref(), Some("apim"));

    let unrelated = headers(&[("x-litellm-key", "unrelated")]);
    let unrelated_request = input(route, &unrelated);
    assert_eq!(api_key(&unrelated_request), None);
    assert_eq!(passed_in_key(&unrelated_request), None);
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
    let authorization = headers(&[("authorization", raw)]);
    let authorization_request = input("/v1/chat/completions", &authorization);
    assert_eq!(api_key(&authorization_request).as_deref(), Some(parsed));
    assert_eq!(passed_in_key(&authorization_request).as_deref(), Some(raw));

    // the custom header is permissive, so its raw text is both keys
    let custom = headers(&[("x-litellm-api-key", "raw-key")]);
    let custom_request = input("/v1/chat/completions", &custom);
    assert_eq!(api_key(&custom_request).as_deref(), Some("raw-key"));
    assert_eq!(passed_in_key(&custom_request).as_deref(), Some("raw-key"));

    let provider = headers(&[("api-key", "azure-key")]);
    let provider_request = input("/v1/chat/completions", &provider);
    assert_eq!(api_key(&provider_request).as_deref(), Some("azure-key"));
    assert_eq!(
        passed_in_key(&provider_request).as_deref(),
        Some("azure-key")
    );
}

#[test]
fn generate_content_query_only() {
    let empty_headers = BTreeMap::new();
    let mut generate = input("/v1beta/models/gemini-pro:generateContent", &empty_headers);
    generate.query_key = Some("q-key");
    assert_eq!(api_key(&generate).as_deref(), Some("q-key"));
    assert_eq!(passed_in_key(&generate).as_deref(), Some("q-key"));

    let mut stream = input(
        "/v1beta/models/gemini-pro:streamGenerateContent",
        &empty_headers,
    );
    stream.query_key = Some("q-key");
    assert_eq!(api_key(&stream).as_deref(), Some("q-key"));

    let mut elsewhere = input("/v1/chat/completions", &empty_headers);
    elsewhere.query_key = Some("q-key");
    assert_eq!(api_key(&elsewhere), None);

    let mut blank = input("/v1beta/models/gemini-pro:generateContent", &empty_headers);
    blank.query_key = Some("");
    assert_eq!(api_key(&blank), None);

    let authorization = headers(&[("authorization", "Bearer auth")]);
    let mut authorized = input("/v1beta/models/gemini-pro:generateContent", &authorization);
    authorized.query_key = Some("q-key");
    assert_eq!(api_key(&authorized).as_deref(), Some("auth"));
}

#[test]
fn duplicate_endpoint_last_match() {
    let first = headers(&[("x-first", "one"), ("x-second", "two")]);
    let first_hooks = vec![
        user_key("/hook", "X-First", PassThroughAuth::Enforced),
        user_key("/hook", "x-second", PassThroughAuth::Enforced),
    ];
    let mut first_request = input("/hook", &first);
    first_request.pass_through_endpoints = Some(&first_hooks);
    assert_eq!(api_key(&first_request).as_deref(), Some("two"));
    assert_eq!(passed_in_key(&first_request).as_deref(), Some("two"));

    // the configured header name is lowercased before the request map is read
    let third = headers(&[("x-third", "three")]);
    let third_hooks = vec![user_key("/hook", "X-Third", PassThroughAuth::Enforced)];
    let mut third_request = input("/hook", &third);
    third_request.pass_through_endpoints = Some(&third_hooks);
    assert_eq!(api_key(&third_request).as_deref(), Some("three"));

    // a declaration for another path leaves the credential alone
    let other = headers(&[("x-first", "one")]);
    let other_hooks = vec![user_key("/elsewhere", "x-first", PassThroughAuth::Enforced)];
    let mut other_request = input("/hook", &other);
    other_request.pass_through_endpoints = Some(&other_hooks);
    assert_eq!(api_key(&other_request), None);

    // a matching declaration without headers leaves the earlier credential
    let authorized = headers(&[("authorization", "Bearer auth")]);
    let authorized_hooks = vec![entry(Some("/hook"), PassThroughAuth::Enforced)];
    let mut authorized_request = input("/hook", &authorized);
    authorized_request.pass_through_endpoints = Some(&authorized_hooks);
    assert_eq!(api_key(&authorized_request).as_deref(), Some("auth"));
    assert_eq!(
        passed_in_key(&authorized_request).as_deref(),
        Some("Bearer auth")
    );

    // an empty header value overwrites the credential with the empty string
    let blank = headers(&[("x-second", "")]);
    let blank_hooks = vec![user_key("/hook", "x-second", PassThroughAuth::Enforced)];
    let mut blank_request = input("/hook", &blank);
    blank_request.pass_through_endpoints = Some(&blank_hooks);
    assert_eq!(api_key(&blank_request).as_deref(), Some(""));
    assert_eq!(passed_in_key(&blank_request).as_deref(), Some(""));
}

fn assert_selected(
    route: &str,
    root: &str,
    map: &BTreeMap<String, String>,
    expected: Option<&str>,
) {
    let request = CredentialInput {
        route,
        headers: map,
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: root,
    };
    assert_eq!(
        selected_key(select(&request).unwrap()).as_deref(),
        expected,
        "{route}"
    );
}

#[test]
fn mapped_prefix_root_and_empty_override() {
    let mapped = headers(&[
        ("litellm_user_api_key", "mapped-key"),
        ("authorization", "Bearer auth"),
    ]);
    assert_selected(
        "/bedrock/model/anthropic.claude-v2",
        "",
        &mapped,
        Some("mapped-key"),
    );
    assert_selected(
        "/proxy/bedrock/model/anthropic.claude-v2",
        "/proxy",
        &mapped,
        Some("mapped-key"),
    );
    // a route outside the configured root is not normalized, so the mapped prefix never matches
    assert_selected(
        "/bedrock/model/anthropic.claude-v2",
        "/proxy",
        &mapped,
        Some("auth"),
    );
    assert_selected("/bedrock/model", "/", &mapped, Some("mapped-key"));
    // the prefix matches without a slash boundary, as the source's startswith does
    assert_selected("/bedrockish/model", "", &mapped, Some("mapped-key"));

    // a present but empty mapped header replaces the credential while the passed-in key stays
    let blank = headers(&[
        ("litellm_user_api_key", ""),
        ("authorization", "Bearer auth"),
    ]);
    assert_selected("/bedrock/model", "", &blank, Some(""));
    assert_eq!(
        passed_in_key(&input("/bedrock/model", &blank)).as_deref(),
        Some("Bearer auth")
    );

    // without the mapped header the standard credential stands
    let standard = headers(&[("authorization", "Bearer auth")]);
    assert_selected("/bedrock/model", "", &standard, Some("auth"));
}

fn selection_for(hooks: &[PassThroughEndpoint], route: &str) -> Selection {
    let map = headers(&[("authorization", "Bearer auth")]);
    let mut request = input(route, &map);
    request.pass_through_endpoints = Some(hooks);
    select(&request).unwrap()
}

#[test]
fn passthrough_auth_exact_true_default() {
    // an absent declaration is enforced
    let missing_hooks = vec![entry(Some("/hook"), PassThroughAuth::Missing)];
    assert_eq!(
        selected_key(selection_for(&missing_hooks, "/hook")).as_deref(),
        Some("auth")
    );

    // an explicit true is enforced
    let enforced_hooks = vec![entry(Some("/hook"), PassThroughAuth::Enforced)];
    assert_eq!(
        selected_key(selection_for(&enforced_hooks, "/hook")).as_deref(),
        Some("auth")
    );

    // any value that is not exactly true disables authentication immediately
    let disabled_hooks = vec![entry(Some("/hook"), PassThroughAuth::Disabled)];
    assert!(matches!(
        selection_for(&disabled_hooks, "/hook"),
        Selection::Disabled
    ));

    // the disabled branch returns before a later langfuse declaration on the same path is parsed
    let disabled_langfuse_hooks = vec![
        entry(Some("/hook"), PassThroughAuth::Disabled),
        langfuse("/hook", PassThroughAuth::Enforced),
    ];
    assert!(matches!(
        selection_for(&disabled_langfuse_hooks, "/hook"),
        Selection::Disabled
    ));

    // a disabled declaration for another path does not affect this route
    let other_path_hooks = vec![entry(Some("/elsewhere"), PassThroughAuth::Disabled)];
    assert_eq!(
        selected_key(selection_for(&other_path_hooks, "/hook")).as_deref(),
        Some("auth")
    );

    // a declaration without a path matches the empty route, as endpoint.get("path", "") does
    let no_path_hooks = vec![entry(None, PassThroughAuth::Disabled)];
    assert!(matches!(
        selection_for(&no_path_hooks, ""),
        Selection::Disabled
    ));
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
    let basic_auth = headers(&[("authorization", "Basic dXNlcjpwYXNz")]);
    let langfuse_hooks = vec![langfuse("/langfuse/hook", PassThroughAuth::Enforced)];
    let mut basic_request = input("/langfuse/hook", &basic_auth);
    basic_request.pass_through_endpoints = Some(&langfuse_hooks);
    assert_eq!(
        selected_key(select(&basic_request).unwrap()).as_deref(),
        Some("user")
    );

    // a malformed payload propagates instead of authenticating
    let malformed_auth = headers(&[("authorization", "Basic YWJjZ=")]);
    let mut malformed_request = input("/langfuse/hook", &malformed_auth);
    malformed_request.pass_through_endpoints = Some(&langfuse_hooks);
    assert!(matches!(
        select(&malformed_request),
        Err(CredentialError::Base64Count(5))
    ));

    // a declaration without a credential fails before any parse
    let empty_headers = BTreeMap::new();
    let mut missing_request = input("/langfuse/hook", &empty_headers);
    missing_request.pass_through_endpoints = Some(&langfuse_hooks);
    assert!(matches!(
        select(&missing_request),
        Err(CredentialError::LangfuseMissing)
    ));
}

#[test]
fn normal_headers_skip_dict_only_branch() {
    let hook_map = headers(&[("x-hook", "hooked")]);
    let hook_entries = vec![user_key("/hook", "x-hook", PassThroughAuth::Enforced)];
    let mut hook_request = input("/hook", &hook_map);
    hook_request.pass_through_endpoints = Some(&hook_entries);

    // a Starlette Headers request never reads this branch
    let starlette_check = check_pass_through(
        &hook_request,
        Some(SecretString::from(String::from("api"))),
        HeaderContainer::Headers(&hook_map),
    )
    .unwrap();
    assert_eq!(checked_key(starlette_check).as_deref(), Some("api"));

    // a plain dict request does
    let dict_check =
        check_pass_through(&hook_request, None, HeaderContainer::Dict(&hook_map)).unwrap();
    assert_eq!(checked_key(dict_check).as_deref(), Some("hooked"));

    // the dict lookup uses the configured name exactly
    let upper = headers(&[("X-Hook", "hooked")]);
    let upper_entries = vec![user_key("/hook", "X-Hook", PassThroughAuth::Enforced)];
    let mut upper_request = input("/hook", &upper);
    upper_request.pass_through_endpoints = Some(&upper_entries);
    let upper_check =
        check_pass_through(&upper_request, None, HeaderContainer::Dict(&upper)).unwrap();
    assert_eq!(checked_key(upper_check).as_deref(), Some("hooked"));

    let lower = headers(&[("x-hook", "hooked")]);
    let lower_check =
        check_pass_through(&upper_request, None, HeaderContainer::Dict(&lower)).unwrap();
    assert_eq!(checked_key(lower_check), None);
}

fn assert_custom_key(map: &BTreeMap<String, String>, name: &str, expected: &str) {
    let key = custom_key_header(map, name);
    assert_eq!(exposed(&key), expected, "the header {name}");
}

#[test]
fn custom_header_casefold_missing_empty_and_strict_parse() {
    let custom_map = headers(&[("x-custom-key", "Bearer sk-abc")]);
    assert_custom_key(&custom_map, "X-Custom-Key", "sk-abc");
    assert_custom_key(&custom_map, "x-custom-key", "sk-abc");

    let missing = headers(&[("x-other", "raw")]);
    assert_custom_key(&missing, "X-Custom-Key", "");

    let empty = headers(&[("x-custom-key", "")]);
    assert_custom_key(&empty, "X-Custom-Key", "");

    // the custom header parses strictly: anything without a known scheme is the empty key
    let schema_less = headers(&[("x-custom-key", "raw-key")]);
    assert_custom_key(&schema_less, "X-Custom-Key", "");

    let lowercase_basic = headers(&[("x-custom-key", "basic abc")]);
    assert_custom_key(&lowercase_basic, "X-Custom-Key", "");

    let basic = headers(&[("x-custom-key", "Basic abc")]);
    assert_custom_key(&basic, "X-Custom-Key", "abc");

    let bearer = headers(&[("x-custom-key", "bearer abc")]);
    assert_custom_key(&bearer, "X-Custom-Key", "abc");

    // a configured name replaces the selected credential even when its header is absent
    let missing_header_map = headers(&[("authorization", "Bearer auth")]);
    let mut missing_header_request = input("/v1/chat/completions", &missing_header_map);
    missing_header_request.custom_key_header_name = Some("X-Custom-Key");
    assert_eq!(
        selected_key(select(&missing_header_request).unwrap()).as_deref(),
        Some("")
    );

    let custom_value_map = headers(&[
        ("authorization", "Bearer auth"),
        ("x-custom-key", "Bearer custom"),
    ]);
    let mut custom_value_request = input("/v1/chat/completions", &custom_value_map);
    custom_value_request.custom_key_header_name = Some("X-Custom-Key");
    assert_eq!(
        selected_key(select(&custom_value_request).unwrap()).as_deref(),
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

    // the three config switches become the mode flags the selector reads
    let settings = Settings {
        metrics_required: true,
        custom_key_header_name: None,
        enable_jwt_auth: AuthSwitch(true),
        enable_oauth2_auth: AuthSwitch(false),
        enable_oauth2_proxy_auth: AuthSwitch(true),
        pass_through_endpoints: None,
    };
    let built = flags(&settings);
    assert!(built.enable_jwt_auth.0);
    assert!(!built.enable_oauth2_auth.0);
    assert!(built.enable_oauth2_proxy_auth.0);
}

fn validator_for(
    token: &str,
    route: &str,
    switches: [bool; 3],
    rules: Option<&[RoutingOverride]>,
) -> SelectedValidator {
    select_mode(token, route, modes(switches), rules)
}

#[test]
fn mode_selection_records_the_validator() {
    let llm = "/v1/chat/completions";
    let info = "/key/info";
    let other = "/not-served";
    let key = "sk-plain-key";
    let unverified = jwt_token(r#"{"iss": "https://issuer.example"}"#);

    assert_eq!(
        validator_for(key, llm, [false, false, false], None),
        SelectedValidator::Key
    );
    assert_eq!(
        validator_for(&unverified, llm, [true, false, false], None),
        SelectedValidator::Jwt
    );
    assert_eq!(
        validator_for(key, llm, [true, false, false], None),
        SelectedValidator::Key
    );

    // global OAuth2 applies to non-JWT tokens on LLM and info routes only
    assert_eq!(
        validator_for(key, llm, [false, true, false], None),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        validator_for(key, info, [false, true, false], None),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        validator_for(key, other, [false, true, false], None),
        SelectedValidator::Key
    );

    // a JWT under enable_jwt_auth skips the global OAuth2 branch
    assert_eq!(
        validator_for(&unverified, llm, [true, true, false], None),
        SelectedValidator::Jwt
    );
}

#[test]
fn mode_selection_applies_proxy_and_routing_overrides() {
    let llm = "/v1/chat/completions";
    let info = "/key/info";
    let other = "/not-served";
    let key = "sk-plain-key";
    let unverified = jwt_token(r#"{"iss": "https://issuer.example"}"#);
    let rules = [override_rule()];

    // the proxy switch wins over the plain key and comes before JWT
    assert_eq!(
        validator_for(key, other, [false, false, true], None),
        SelectedValidator::Oauth2Proxy
    );
    assert_eq!(
        validator_for(&unverified, llm, [true, false, true], None),
        SelectedValidator::Oauth2Proxy
    );

    // a matching override sends the JWT to OAuth2 on LLM and info routes only
    assert_eq!(
        validator_for(&unverified, llm, [true, false, false], Some(&rules)),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        validator_for(&unverified, info, [true, false, false], Some(&rules)),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        validator_for(&unverified, other, [true, false, false], Some(&rules)),
        SelectedValidator::Jwt
    );

    // another issuer does not match, and the override is inert without the JWT switch
    let other_issuer = jwt_token(r#"{"iss": "https://other.example"}"#);
    assert_eq!(
        validator_for(&other_issuer, llm, [true, false, false], Some(&rules)),
        SelectedValidator::Jwt
    );
    assert_eq!(
        validator_for(&unverified, llm, [false, false, false], Some(&rules)),
        SelectedValidator::Key
    );
    assert_eq!(
        validator_for(&unverified, llm, [true, false, false], Some(&[])),
        SelectedValidator::Jwt
    );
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
