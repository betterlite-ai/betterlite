#![cfg(test)]

use std::time::Duration;

use betterlite_bedrock::aws_endpoints::live_reads::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_REGION, AWS_REGION_NAME,
    BEDROCK_MANTLE_API_BASE, BEDROCK_MANTLE_API_KEY, BEDROCK_MANTLE_REGION,
};
use betterlite_bedrock::nova_chat::direct::{API_BASE_VARIABLE, API_KEY_VARIABLE};
use betterlite_http_fixture::reply::reply as answer;
use betterlite_http_fixture::server::serve;
use rstest::rstest;

use super::super::BedrockChat;
use super::catalog;
use super::execution::{chat_operation, signed_call};
use super::live_environment::{Live, NAMED_REGION, UPSTREAM_BASE, live_config, live_deployment};
use crate::prepared::PreparedRequest;
use crate::provider::{Adapter as _, Provider};

const MANTLE_MODEL: &str = "openai.gpt-oss-20b";
const MANTLE_KEY: &str = "vault-mantle-key";
const READER_BASE: &str = "https://reader-mantle.example/v1";

fn mantle(model: &str, params: &str, startup: &[(&str, &str)]) -> Live {
    let source = format!(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: bedrock_mantle/{model}\n{params}"
    );
    live_config(&source, None, startup)
}

fn nova(settings: &str, params: &str) -> Live {
    let source = format!(
        "{settings}model_list:\n  - model_name: first\n    litellm_params:\n      model: amazon_nova/nova-micro-v1\n{params}"
    );
    live_config(&source, None, &[])
}

// the URL and the authorization the staged call signs
async fn signed(live: &mut Live, provider: BedrockChat) -> (String, String) {
    let prepared = live.staged_as(provider).await;
    let (url, headers, _) = signed_call(&live.inputs, prepared).await;
    let authorization = headers.get("authorization").expect("an authorization");
    (url, authorization.to_str().unwrap().to_owned())
}

async fn stage_reads(live: &mut Live, provider: BedrockChat) -> Vec<String> {
    let operation = chat_operation(&live.inputs, false);
    Provider::BedrockChat(provider)
        .credentials(&operation, &mut live.inputs)
        .await
        .expect("the stage reads");
    live.aws_reads()
}

// the URL and the authorization of the OpenAI-compatible request a staged Nova call prepares
async fn nova_target(live: &mut Live) -> (String, String) {
    let PreparedRequest::Chat(chat) = live.staged_as(BedrockChat::Nova).await else {
        panic!("a Nova chat request")
    };
    let authorization = chat.http.headers.get("authorization").expect("a key");
    (
        chat.http.url.to_string(),
        authorization.to_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn live_mantle_the_reader_key_reaches_the_upstream() {
    let body = r#"{"id":"chatcmpl-answer","model":"openai.gpt-oss-20b","created":1,"object":"chat.completion","choices":[]}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let base = format!("      api_base: http://{}/v1\n", serving.address);
    let mut live = mantle(MANTLE_MODEL, &base, &[]);
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let prepared = live.staged_as(BedrockChat::Mantle).await;
    let (_, runtime, _) = live.inputs.bedrock().unwrap();
    BedrockChat::Mantle
        .execute(&runtime.remote.client, &prepared, &live.inputs)
        .await
        .expect("the call reaches the mock");
    let head = serving.finish().unwrap().head.to_lowercase();
    assert!(
        head.contains("authorization: bearer vault-mantle-key"),
        "{head}"
    );
}

#[tokio::test]
async fn live_mantle_a_rotated_key_reaches_the_next_call() {
    let mut live = mantle(MANTLE_MODEL, UPSTREAM_BASE, &[]);
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let (_, first) = signed(&mut live, BedrockChat::Mantle).await;
    live.answer(BEDROCK_MANTLE_API_KEY, "rotated-mantle-key");
    let (_, second) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(first, "Bearer vault-mantle-key");
    assert_eq!(second, "Bearer rotated-mantle-key");
}

#[tokio::test]
async fn live_mantle_the_aws_bearer_follows_an_unset_mantle_key() {
    let mut live = mantle(MANTLE_MODEL, &format!("{UPSTREAM_BASE}{NAMED_REGION}"), &[]);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-aws-bearer");
    let (_, authorization) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(authorization, "Bearer vault-aws-bearer");
    assert_eq!(
        live.aws_reads(),
        [BEDROCK_MANTLE_API_KEY, AWS_BEARER_TOKEN_BEDROCK]
    );
}

#[tokio::test]
async fn live_mantle_a_deployment_key_reads_no_bearer() {
    let key = "      api_key: own-key\n";
    let mut live = mantle(
        MANTLE_MODEL,
        &format!("{UPSTREAM_BASE}{NAMED_REGION}{key}"),
        &[],
    );
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let (_, authorization) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(authorization, "Bearer own-key");
    assert!(live.aws_reads().is_empty());
}

#[tokio::test]
async fn live_mantle_the_reader_base_replaces_the_startup_base() {
    let startup = [(BEDROCK_MANTLE_API_BASE, "https://startup-mantle.example/v1")];
    let mut live = mantle(MANTLE_MODEL, NAMED_REGION, &startup);
    live.answer(BEDROCK_MANTLE_API_BASE, READER_BASE);
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let (url, _) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(url, format!("{READER_BASE}/chat/completions"));
}

#[tokio::test]
async fn live_mantle_the_reader_region_names_the_base() {
    let mut live = mantle(MANTLE_MODEL, "", &[]);
    live.answer(BEDROCK_MANTLE_REGION, "eu-west-1");
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let (url, _) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(
        url,
        "https://bedrock-mantle.eu-west-1.api.aws/v1/chat/completions"
    );
}

// the attempt's region skips BEDROCK_MANTLE_REGION and names the endpoint the plan builds
#[tokio::test]
async fn routed_mantle_region() {
    let mut live = mantle(MANTLE_MODEL, "", &[]);
    live.answer(BEDROCK_MANTLE_REGION, "us-east-2");
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    live.route(Some("eu-west-1"), None, &[]);
    let (url, _) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(
        url,
        "https://bedrock-mantle.eu-west-1.api.aws/v1/chat/completions"
    );
    assert!(
        !live
            .aws_reads()
            .iter()
            .any(|name| name == BEDROCK_MANTLE_REGION)
    );
}

#[tokio::test]
async fn live_mantle_a_region_prefix_reads_no_region_name() {
    let mut live = mantle(&format!("us-east-1/{MANTLE_MODEL}"), UPSTREAM_BASE, &[]);
    assert_eq!(
        stage_reads(&mut live, BedrockChat::Mantle).await,
        [BEDROCK_MANTLE_API_KEY, AWS_BEARER_TOKEN_BEDROCK]
    );
}

#[tokio::test]
async fn live_mantle_reads_region_then_base_then_bearer() {
    let mut live = mantle(MANTLE_MODEL, "", &[]);
    assert_eq!(
        stage_reads(&mut live, BedrockChat::Mantle).await,
        [
            BEDROCK_MANTLE_REGION,
            AWS_REGION_NAME,
            AWS_REGION,
            BEDROCK_MANTLE_API_BASE,
            BEDROCK_MANTLE_API_KEY,
            AWS_BEARER_TOKEN_BEDROCK
        ]
    );
}

#[tokio::test]
async fn live_mantle_a_value_written_after_startup_reaches_the_next_call() {
    let hosted = [AWS_BEARER_TOKEN_BEDROCK];
    let source = format!(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: bedrock_mantle/{MANTLE_MODEL}\n{UPSTREAM_BASE}"
    );
    let mut live = live_config(&source, Some(hosted.as_slice()), &[]);
    live.map.lock().await.insert(
        BEDROCK_MANTLE_API_KEY.to_owned(),
        "written-mantle-key".to_owned(),
    );
    let (_, authorization) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(authorization, "Bearer written-mantle-key");
}

#[tokio::test]
async fn live_mantle_the_mantle_route_reads_the_mantle_base() {
    let mut live = live_deployment(
        "mantle/anthropic.claude-mythos-preview",
        NAMED_REGION,
        None,
        &[],
    );
    live.answer(BEDROCK_MANTLE_API_BASE, "https://reader-mantle.example");
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-aws-bearer");
    let (url, authorization) = signed(&mut live, BedrockChat::Runtime).await;
    assert_eq!(url, "https://reader-mantle.example/anthropic/v1/messages");
    assert_eq!(authorization, "Bearer vault-aws-bearer");
    assert_eq!(
        live.aws_reads(),
        [BEDROCK_MANTLE_API_BASE, AWS_BEARER_TOKEN_BEDROCK]
    );
    assert!(
        !live
            .aws_reads()
            .iter()
            .any(|name| name == AWS_BEDROCK_RUNTIME_ENDPOINT)
    );
}

// the Mantle base takes api_base, then the row's aws_bedrock_runtime_endpoint, then BEDROCK_MANTLE_API_BASE
#[tokio::test]
async fn mantle_route_takes_the_row_endpoint() {
    let model = "mantle/anthropic.claude-mythos-preview";
    let mut live = live_deployment(model, NAMED_REGION, None, &[]);
    live.answer(BEDROCK_MANTLE_API_BASE, "https://reader-mantle.example");
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-aws-bearer");
    live.route(None, Some("https://row-mantle.example"), &[]);
    let (url, _) = signed(&mut live, BedrockChat::Runtime).await;
    assert_eq!(url, "https://row-mantle.example/anthropic/v1/messages");
    assert_eq!(live.aws_reads(), [AWS_BEARER_TOKEN_BEDROCK]);
}

// a dropped endpoint gives way to BEDROCK_MANTLE_API_BASE again
#[tokio::test]
async fn mantle_route_dropped_endpoint_reads_the_base() {
    let model = "mantle/anthropic.claude-mythos-preview";
    let mut live = live_deployment(model, NAMED_REGION, None, &[]);
    live.answer(BEDROCK_MANTLE_API_BASE, "https://reader-mantle.example");
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-aws-bearer");
    let dropped = ["aws_bedrock_runtime_endpoint"];
    live.route(None, Some("https://row-mantle.example"), &dropped);
    let (url, _) = signed(&mut live, BedrockChat::Runtime).await;
    assert_eq!(url, "https://reader-mantle.example/anthropic/v1/messages");
    assert_eq!(
        live.aws_reads(),
        [BEDROCK_MANTLE_API_BASE, AWS_BEARER_TOKEN_BEDROCK]
    );
}

// the row's endpoint stands in for an unset api_base on the Mantle route, converse_like/ stripped or not, and keeps its /v1
#[rstest]
#[case::mantle("mantle/anthropic.claude-mythos-preview")]
#[case::converse_like("converse_like/mantle/anthropic.claude-mythos-preview")]
#[tokio::test]
async fn mantle_route_keeps_the_endpoint_path(#[case] model: &str) {
    let mut live = live_deployment(model, NAMED_REGION, None, &[]);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-aws-bearer");
    live.route(None, Some("https://row-mantle.example/v1"), &[]);
    let (url, _) = signed(&mut live, BedrockChat::Runtime).await;
    assert_eq!(url, "https://row-mantle.example/v1/anthropic/v1/messages");
}

// direct Mantle picks BEDROCK_MANTLE_REGION and never the session region, so an invalid AWS_DEFAULT_REGION stops no read
#[tokio::test]
async fn direct_mantle_skips_session_region() {
    let startup = [("AWS_DEFAULT_REGION", "EU_WEST_1")];
    let mut live = mantle(MANTLE_MODEL, "", &startup);
    live.answer(BEDROCK_MANTLE_REGION, "eu-west-1");
    live.answer(BEDROCK_MANTLE_API_BASE, READER_BASE);
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let (url, authorization) = signed(&mut live, BedrockChat::Mantle).await;
    assert_eq!(url, format!("{READER_BASE}/chat/completions"));
    assert_eq!(authorization, "Bearer vault-mantle-key");
}

// an invalid BEDROCK_MANTLE_REGION stops the base and bearer reads
#[tokio::test]
async fn invalid_mantle_region_stops_reads() {
    let mut live = mantle(MANTLE_MODEL, "", &[]);
    live.answer(BEDROCK_MANTLE_REGION, "EU_WEST_1");
    assert_eq!(
        stage_reads(&mut live, BedrockChat::Mantle).await,
        [BEDROCK_MANTLE_REGION]
    );
}

#[tokio::test]
async fn live_mantle_the_plain_prepare_keeps_the_section_values() {
    let startup = [(BEDROCK_MANTLE_API_KEY, "startup-mantle-key")];
    let live = mantle(MANTLE_MODEL, UPSTREAM_BASE, &startup);
    live.answer(BEDROCK_MANTLE_API_KEY, MANTLE_KEY);
    let prepared = BedrockChat::Mantle
        .prepare(
            &chat_operation(&live.inputs, false),
            &live.inputs,
            &catalog(),
        )
        .unwrap();
    let (_, headers, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(
        headers.get("authorization").unwrap(),
        "Bearer startup-mantle-key"
    );
    assert!(live.aws_reads().is_empty());
}

#[tokio::test]
async fn live_nova_reads_the_key_before_the_base_and_sends_both() {
    let mut live = nova("", "");
    live.answer(API_KEY_VARIABLE, "vault-nova-key");
    live.answer(API_BASE_VARIABLE, "https://reader-nova.example/v1");
    let (url, authorization) = nova_target(&mut live).await;
    assert_eq!(live.aws_reads(), [API_KEY_VARIABLE, API_BASE_VARIABLE]);
    assert_eq!(url, "https://reader-nova.example/v1/chat/completions");
    assert_eq!(authorization, "Bearer vault-nova-key");
}

#[tokio::test]
async fn live_nova_the_module_key_and_a_deployment_base_read_nothing() {
    let settings = "litellm_settings:\n  amazon_nova_api_key: module-nova-key\n";
    let mut live = nova(settings, UPSTREAM_BASE);
    live.answer(API_KEY_VARIABLE, "vault-nova-key");
    let (url, authorization) = nova_target(&mut live).await;
    assert!(live.aws_reads().is_empty());
    assert_eq!(url, "https://upstream.example/chat/completions");
    assert_eq!(authorization, "Bearer module-nova-key");
}

// the row's endpoint stays with its own call, so a later call on the same deployment that drops it reads BEDROCK_MANTLE_API_BASE
#[tokio::test]
async fn converse_like_mantle_endpoint_stays_per_call() {
    let model = "converse_like/mantle/anthropic.claude-mythos-preview";
    let mut live = live_deployment(model, NAMED_REGION, None, &[]);
    live.answer(BEDROCK_MANTLE_API_BASE, "https://reader-mantle.example");
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-aws-bearer");
    live.route(None, Some("https://row-mantle.example/v1"), &[]);
    let (first, _) = signed(&mut live, BedrockChat::Runtime).await;
    let dropped = ["aws_bedrock_runtime_endpoint"];
    live.route(None, Some("https://row-mantle.example/v1"), &dropped);
    let (second, _) = signed(&mut live, BedrockChat::Runtime).await;
    assert_eq!(first, "https://row-mantle.example/v1/anthropic/v1/messages");
    assert_eq!(
        second,
        "https://reader-mantle.example/anthropic/v1/messages"
    );
    assert!(live.inputs.api_base.is_empty());
}
