#![cfg(test)]

pub(crate) mod gateway;
mod live_keys;
mod logging;
mod send;

use super::fixtures::{Case, execute};
use rstest::rstest;
use serde::Deserialize;
use std::{fs, path::Path};
use tokio::runtime::Builder;

#[derive(Deserialize)]
struct Calls {
    call: Call,
}
#[derive(Deserialize)]
struct Call {
    anthropic_provider: Case,
}

#[derive(Clone, Copy)]
enum Family {
    Helper(&'static str),
    Gateway(&'static str),
}

const HTTP: &str = "anthropic_provider_dispatch_http";
const STREAM: &str = "anthropic_provider_dispatch_stream";
const THINKING: &str = "anthropic_provider_dispatch_thinking";
const UPSTREAM_ERROR: &str = "anthropic_provider_dispatch_error";
const UNSUPPORTED_PARAM: &str = "anthropic_provider_unsupported_param";
const DROPPED_PARAM: &str = "anthropic_provider_dropped_param";
const REMOTE_FILE: &str = "anthropic_provider_remote_file";
const REMOTE_FILE_ERROR: &str = "anthropic_provider_remote_file_error";
const DEPLOYMENT_DROP_PARAMS: &str = "anthropic_provider_deployment_drop_params";
const REQUEST_DROP_PARAMS_WINS: &str = "anthropic_provider_request_drop_params_wins";
const NESTED_DROP_PATH: &str = "anthropic_provider_nested_drop_path";

// One row per anthropic-provider oracle case file, then one per loopback gateway case.
#[rstest]
#[case::anthropic_chat_dispatch(Family::Helper("anthropic-chat-dispatch"))]
#[case::anthropic_legacy_dispatch(Family::Helper("anthropic-legacy-dispatch"))]
#[case::anthropic_count_dispatch(Family::Helper("anthropic-count-dispatch"))]
#[case::anthropic_batch_file_dispatch(Family::Helper("anthropic-batch-file-dispatch"))]
#[case::messages_default_base(Family::Helper("messages-default-base"))]
#[case::legacy_default_base(Family::Helper("legacy-default-base"))]
#[case::url_suffix_enabled(Family::Helper("url-suffix-enabled"))]
#[case::url_suffix_disabled(Family::Helper("url-suffix-disabled"))]
#[case::provider_config_selection(Family::Helper("provider-config-selection"))]
#[case::config_url_selector(Family::Helper("config-url-selector"))]
#[case::anthropic_provider_dispatch_http(Family::Gateway(HTTP))]
#[case::anthropic_provider_dispatch_stream(Family::Gateway(STREAM))]
#[case::anthropic_provider_dispatch_thinking(Family::Gateway(THINKING))]
#[case::anthropic_provider_dispatch_error(Family::Gateway(UPSTREAM_ERROR))]
#[case::anthropic_provider_unsupported_param(Family::Gateway(UNSUPPORTED_PARAM))]
#[case::anthropic_provider_dropped_param(Family::Gateway(DROPPED_PARAM))]
#[case::anthropic_provider_remote_file(Family::Gateway(REMOTE_FILE))]
#[case::anthropic_provider_remote_file_error(Family::Gateway(REMOTE_FILE_ERROR))]
#[case::anthropic_provider_deployment_drop_params(Family::Gateway(DEPLOYMENT_DROP_PARAMS))]
#[case::anthropic_provider_request_drop_params_wins(Family::Gateway(REQUEST_DROP_PARAMS_WINS))]
#[case::anthropic_provider_nested_drop_path(Family::Gateway(NESTED_DROP_PATH))]
#[tokio::test]
async fn anthropic_dispatch_cases(#[case] family: Family) {
    match family {
        Family::Helper(name) => {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tools/oracle/cases/helpers/providers/anthropic-provider")
                .join(format!("{name}.yaml"));
            let source = fs::read_to_string(path).unwrap();
            let case: Calls = serde_saphyr::from_str(&source).unwrap();
            let actual = execute(&case.call.anthropic_provider).await.unwrap();
            assert_eq!(actual, case.call.anthropic_provider.expected);
        }
        Family::Gateway(name) => gateway::check(name).await,
    }
}

#[test]
fn anthropic_provider_credential_identity_isolation() {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let mut case = single_chat_case();
    let mut second = case.call.anthropic_provider.inputs[0].clone();
    second.api_key = Some(secrecy::SecretString::from("sk-second-identity"));
    second.expected_key.clone_from(&second.api_key);
    second
        .headers
        .insert("x-oracle".to_owned(), secrecy::SecretString::from("second"));
    case.call.anthropic_provider.inputs.push(second);
    let first = runtime
        .block_on(execute(&case.call.anthropic_provider))
        .unwrap();
    let repeat = runtime
        .block_on(execute(&case.call.anthropic_provider))
        .unwrap();
    assert_eq!(first, repeat);
    assert_ne!(first[0], first[1]);
    let encoded = serde_json::to_string(&first).unwrap();
    assert_eq!(encoded.matches("\"auth_matches\":true").count(), 2);
    assert!(!encoded.contains("sk-second-identity"));
    assert!(!encoded.contains("sk-oracle-explicit"));
}

#[test]
fn anthropic_provider_secret_safe_failure() {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let mut case = single_chat_case();
    case.call.anthropic_provider.inputs[0].failure = Some(503);
    let input = &mut case.call.anthropic_provider.inputs[0];
    input.headers.insert(
        "Authorization".to_owned(),
        secrecy::SecretString::from("Bearer sk-header-auth"),
    );
    input.headers.insert(
        "x-api-key".to_owned(),
        secrecy::SecretString::from("sk-header-key"),
    );
    input.environment.api_key = Some(secrecy::SecretString::from("sk-environment-key"));
    let call = super::completion::CompletionCall::from(&*input);
    let shown = format!("{call:?} {:?}", input.environment);
    assert!(!shown.contains("sk-header-auth"));
    assert!(!shown.contains("sk-header-key"));
    assert!(!shown.contains("sk-environment-key"));
    let globals = super::base::Globals {
        api_key: input.api_key.clone(),
        api_base: None,
        anthropic_key: None,
    };
    assert!(!format!("{globals:?}").contains("sk-oracle-explicit"));
    let result = runtime
        .block_on(execute(&case.call.anthropic_provider))
        .unwrap();
    let shown_result = format!("{result:?}");
    assert!(shown_result.contains("503"));
    assert!(!shown_result.contains("sk-oracle-explicit"));
    assert!(!shown_result.contains("sk-header-auth"));
    assert!(!shown_result.contains("sk-header-key"));
    assert!(!shown_result.contains("sk-environment-key"));
    assert!(!result[0].post_call);
}

fn single_chat_case() -> Calls {
    let source = include_str!(
        "../../../../tools/oracle/cases/helpers/providers/anthropic-provider/anthropic-chat-dispatch.yaml"
    );
    let mut case: Calls = serde_saphyr::from_str(source).unwrap();
    case.call.anthropic_provider.inputs.truncate(1);
    case.call.anthropic_provider.expected.truncate(1);
    case
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::prepared::PreparedRequest;
    use gateway::support;
    let mut harness = support::Harness::start(vec![gateway::buffered()]).await;
    let request = support::chat(&gateway::chat_body(""));
    let headers = fixture::supplied(&request);
    let (prepared, _response) = headers
        .scope(support::upstream(&harness, request))
        .await
        .unwrap();
    let PreparedRequest::Anthropic(retained) = prepared else {
        panic!("expected Anthropic")
    };
    fixture::private(&retained.chat.request);
    let requests = harness.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-trace"), Some("visible"));
    assert_eq!(requests[0].header("cookie"), Some("credential-sentinel"));
    fixture::clean(&requests[0].body);
}

#[test]
fn text_headers_protect_oauth_and_cookie_through_selection() {
    use super::gateway::live_credentials::caller_headers;
    use betterlite_openai::text_completion_execution::http::headers::Headers;
    use secrecy::ExposeSecret as _;

    let headers: Headers = serde_json::from_str(
        r#"{"authorization":"Bearer sk-ant-oat-sentinel","Cookie":"credential-sentinel","Authorization":"discarded"}"#,
    ).unwrap();
    let selected = caller_headers(headers).unwrap();
    assert_eq!(selected.len(), 2);
    assert_eq!(
        selected["authorization"].0.expose_secret(),
        "Bearer sk-ant-oat-sentinel"
    );
    assert_eq!(selected["Cookie"].0.expose_secret(), "credential-sentinel");
    assert!(!format!("{selected:?}").contains("sentinel"));
}
