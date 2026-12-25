#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::aws_endpoints::live_reads::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_REGION, AWS_REGION_NAME,
};
use betterlite_http_fixture::reply::reply as answer;
use betterlite_http_fixture::server::serve;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;

use super::super::BedrockChat;
use super::catalog;
use super::execution::{chat_operation, configured_with, prepare, signed_call};
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};

type LiveMap = Arc<AsyncMutex<BTreeMap<String, String>>>;

const VAULT_BEARER: &str = "vault-bearer";
const NAMED_REGION: &str = "      aws_region_name: us-east-1\n";
const UPSTREAM_BASE: &str = "      api_base: https://upstream.example\n";

struct Live {
    inputs: Deployment,
    reader: Arc<RecordingReader>,
    map: LiveMap,
}

impl Live {
    fn answer(&self, name: &str, value: &str) {
        let mut answers = self.reader.answers.lock().unwrap();
        answers.insert(name.to_owned(), value.to_owned());
    }

    // the AWS names the stage asked the manager for, in order; the Claude platform names stay out
    fn aws_reads(&self) -> Vec<String> {
        let reads = self.reader.reads.lock().unwrap();
        reads
            .iter()
            .filter(|name| name.starts_with("AWS_"))
            .cloned()
            .collect()
    }

    // Provider::prepare_with_secrets runs the credentials stage over the call's own deployment copy, which execute then reads
    async fn staged(&mut self) -> PreparedRequest {
        let operation = chat_operation(&self.inputs, false);
        Provider::BedrockChat(BedrockChat::Runtime)
            .prepare_with_secrets(&operation, &mut self.inputs, &catalog())
            .await
            .expect("the staged prepare")
    }

    async fn authorization(&mut self) -> String {
        let prepared = self.staged().await;
        let (_, headers, _) = signed_call(&self.inputs, prepared).await;
        let value = headers.get("authorization").expect("an authorization");
        value.to_str().unwrap().to_owned()
    }
}

// one Bedrock deployment over a startup map; hosted None asks the reader for every name, Some for the listed ones only
fn live_deployment(
    model: &str,
    params: &str,
    hosted: Option<&[&str]>,
    startup: &[(&str, &str)],
) -> Live {
    let source = format!(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: bedrock/{model}\n{params}"
    );
    let mut environment =
        BTreeMap::from([("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned())]);
    for (name, value) in startup {
        environment.insert((*name).to_owned(), (*value).to_owned());
    }
    let reader = Arc::new(RecordingReader::default());
    let map = Arc::new(AsyncMutex::new(environment.clone()));
    let hosted_keys = hosted.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    let secrets = live_with_reader(Arc::clone(&reader), hosted_keys, Arc::clone(&map));
    let mut inputs = configured_with(&source, environment, secrets);
    model.clone_into(&mut inputs.model);
    Live {
        inputs,
        reader,
        map,
    }
}

fn bearer_deployment(params: &str) -> Live {
    let live = live_deployment("chat_completions/test", params, None, &[]);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, VAULT_BEARER);
    live
}

#[tokio::test]
async fn live_aws_the_reader_bearer_reaches_the_upstream() {
    let body = r#"{"id":"chatcmpl-answer","model":"test","created":1,"object":"chat.completion","choices":[]}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let base = format!("      api_base: http://{}\n", serving.address);
    let mut live = bearer_deployment(&format!("{base}{NAMED_REGION}"));
    let prepared = live.staged().await;
    let (_, runtime, _) = live.inputs.bedrock().unwrap();
    BedrockChat::Runtime
        .execute(&runtime.remote.client, &prepared, &live.inputs)
        .await
        .expect("the call reaches the mock");
    let head = serving.finish().unwrap().head.to_lowercase();
    assert!(
        head.contains("authorization: bearer vault-bearer"),
        "{head}"
    );
    assert_eq!(
        live.aws_reads(),
        [AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
}

#[tokio::test]
async fn live_aws_a_rotated_bearer_reaches_the_next_call() {
    let mut live = bearer_deployment(&format!("{UPSTREAM_BASE}{NAMED_REGION}"));
    let first = live.authorization().await;
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "rotated-bearer");
    let second = live.authorization().await;
    assert_eq!(first, "Bearer vault-bearer");
    assert_eq!(second, "Bearer rotated-bearer");
}

#[tokio::test]
async fn live_aws_a_deployment_key_reads_no_bearer() {
    let key = "      api_key: own-key\n";
    let mut live = bearer_deployment(&format!("{UPSTREAM_BASE}{NAMED_REGION}{key}"));
    assert_eq!(live.authorization().await, "Bearer own-key");
    assert_eq!(live.aws_reads(), [AWS_BEDROCK_RUNTIME_ENDPOINT]);
}

#[tokio::test]
async fn live_aws_an_unnamed_region_reads_both_region_names_first() {
    let mut live = bearer_deployment(UPSTREAM_BASE);
    assert_eq!(live.authorization().await, "Bearer vault-bearer");
    assert_eq!(
        live.aws_reads(),
        [
            AWS_REGION_NAME,
            AWS_REGION,
            AWS_BEARER_TOKEN_BEDROCK,
            AWS_BEDROCK_RUNTIME_ENDPOINT
        ]
    );
}

#[tokio::test]
async fn live_aws_the_reader_endpoint_routes_a_converse_call() {
    let startup = [(AWS_BEDROCK_RUNTIME_ENDPOINT, "https://startup.example")];
    let key = "      api_key: own-key\n";
    let mut live = live_deployment(
        "converse/test",
        &format!("{NAMED_REGION}{key}"),
        None,
        &startup,
    );
    live.answer(AWS_BEDROCK_RUNTIME_ENDPOINT, "https://reader.example");
    live.inputs.api_base = String::new();
    let prepared = live.staged().await;
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(url, "https://reader.example/model/test/converse");
}

#[tokio::test]
async fn live_aws_a_region_written_after_startup_reaches_the_next_call() {
    let hosted = [AWS_BEARER_TOKEN_BEDROCK];
    let mut live = live_deployment("chat_completions/test", "", Some(hosted.as_slice()), &[]);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, VAULT_BEARER);
    live.inputs.api_base = String::new();
    live.map
        .lock()
        .await
        .insert(AWS_REGION_NAME.to_owned(), "eu-west-3".to_owned());
    let prepared = live.staged().await;
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert!(url.contains("eu-west-3"), "{url}");
}

#[rstest]
#[case::mantle(BedrockChat::Mantle)]
#[case::nova(BedrockChat::Nova)]
#[tokio::test]
async fn live_aws_mantle_and_nova_read_nothing(#[case] provider: BedrockChat) {
    let mut live = live_deployment("chat_completions/test", UPSTREAM_BASE, None, &[]);
    let operation = chat_operation(&live.inputs, false);
    Provider::BedrockChat(provider)
        .credentials(&operation, &mut live.inputs)
        .await
        .expect("the stage reads nothing");
    assert!(live.aws_reads().is_empty());
    assert!(live.inputs.aws_environment.is_none());
}

#[tokio::test]
async fn live_aws_the_plain_prepare_keeps_the_startup_values() {
    let startup = [(AWS_BEARER_TOKEN_BEDROCK, "startup-bearer")];
    let params = format!("{UPSTREAM_BASE}{NAMED_REGION}");
    let live = live_deployment("chat_completions/test", &params, None, &startup);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, VAULT_BEARER);
    let prepared = prepare(&live.inputs, false);
    let (_, headers, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(
        headers.get("authorization").unwrap(),
        "Bearer startup-bearer"
    );
    assert!(live.aws_reads().is_empty());
}
