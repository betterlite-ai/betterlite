#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::aws_endpoints::live_reads::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_REGION, AWS_REGION_NAME,
    AttemptKeys, AwsEnvironment,
};
use betterlite_http_fixture::reply::reply as answer;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::super::BedrockChat;
use super::catalog;
use super::execution::{chat_operation, configured_with, prepare, signed_call};
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{ChatOperation, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};

type LiveMap = Arc<AsyncMutex<BTreeMap<String, String>>>;

const VAULT_BEARER: &str = "vault-bearer";
pub(super) const NAMED_REGION: &str = "      aws_region_name: us-east-1\n";
pub(super) const UPSTREAM_BASE: &str = "      api_base: https://upstream.example\n";
// the names the credential stage reads; the Claude platform names stay out
const STAGE_PREFIXES: [&str; 3] = ["AWS_", "BEDROCK_MANTLE_", "AMAZON_NOVA_"];

pub(super) struct Live {
    pub(super) inputs: Deployment,
    pub(super) reader: Arc<RecordingReader>,
    pub(super) map: LiveMap,
}

impl Live {
    pub(super) fn answer(&self, name: &str, value: &str) {
        let mut answers = self.reader.answers.lock().unwrap();
        answers.insert(name.to_owned(), value.to_owned());
    }

    // the stage names asked of the manager, in order
    pub(super) fn aws_reads(&self) -> Vec<String> {
        let reads = self.reader.reads.lock().unwrap();
        reads
            .iter()
            .filter(|name| STAGE_PREFIXES.iter().any(|prefix| name.starts_with(prefix)))
            .cloned()
            .collect()
    }

    // the AWS parameters a router attempt pins on the call's deployment before staging
    pub(super) fn route(&mut self, region: Option<&str>, endpoint: Option<&str>, dropped: &[&str]) {
        let keys = AttemptKeys {
            access_key_id: None,
            secret_access_key: None,
            session_token: None,
            region_name: region.map(str::to_owned),
            session_name: None,
            profile_name: None,
            role_name: None,
            web_identity_token: None,
            external_id: None,
            session_tags: None,
            sts_endpoint: None,
            runtime_endpoint: endpoint.map(str::to_owned),
            dropped: dropped.iter().map(|name| (*name).to_owned()).collect(),
            resolved: None,
            routed: true,
            mantle_base: None,
        };
        self.inputs.aws_environment = Some(AwsEnvironment {
            region_name: None,
            region: None,
            runtime_endpoint: None,
            bearer_token: None,
            mantle_region: None,
            mantle_api_base: None,
            mantle_api_key: None,
            attempt_keys: Some(keys),
        });
    }

    // Provider::prepare_with_secrets runs the credentials stage over the call's own deployment copy, which execute then reads
    async fn staged(&mut self) -> PreparedRequest {
        self.staged_as(BedrockChat::Runtime).await
    }

    pub(super) async fn staged_as(&mut self, provider: BedrockChat) -> PreparedRequest {
        let operation = chat_operation(&self.inputs, false);
        Provider::BedrockChat(provider)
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

pub(super) fn live_deployment(
    model: &str,
    params: &str,
    hosted: Option<&[&str]>,
    startup: &[(&str, &str)],
) -> Live {
    let source = format!(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: bedrock/{model}\n{params}"
    );
    let mut live = live_config(&source, hosted, startup);
    model.clone_into(&mut live.inputs.model);
    live
}

// one deployment over a startup map; hosted None asks the reader for every name, Some for the listed ones only
pub(super) fn live_config(source: &str, hosted: Option<&[&str]>, startup: &[(&str, &str)]) -> Live {
    let mut environment =
        BTreeMap::from([("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned())]);
    for (name, value) in startup {
        environment.insert((*name).to_owned(), (*value).to_owned());
    }
    let reader = Arc::new(RecordingReader::default());
    let map = Arc::new(AsyncMutex::new(environment.clone()));
    let hosted_keys = hosted.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    let secrets = live_with_reader(Arc::clone(&reader), hosted_keys, Arc::clone(&map));
    let inputs = configured_with(source, environment, secrets);
    Live {
        inputs,
        reader,
        map,
    }
}

// stages a Runtime chat whose request carries these fields, in place of chat_operation's
async fn stage_fields(live: &mut Live, fields: &str) -> Vec<String> {
    let source = format!(
        r#"{{"model":"client","messages":[{{"role":"user","content":"hello"}}],{fields}}}"#
    );
    let chat = Box::new(ChatOperation {
        request: ChatRequest::parse(source.as_bytes()).unwrap(),
        model: live.inputs.model.clone(),
        control: ControlOptions::default(),
    });
    Provider::BedrockChat(BedrockChat::Runtime)
        .credentials(&OperationRequest::Chat(chat), &mut live.inputs)
        .await
        .expect("the stage reads");
    live.aws_reads()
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
async fn live_aws_mantle_and_nova_read_no_runtime_endpoint(#[case] provider: BedrockChat) {
    let mut live = live_deployment("chat_completions/test", UPSTREAM_BASE, None, &[]);
    let operation = chat_operation(&live.inputs, false);
    Provider::BedrockChat(provider)
        .credentials(&operation, &mut live.inputs)
        .await
        .expect("the stage reads its own names");
    assert!(
        !live
            .aws_reads()
            .iter()
            .any(|name| name == AWS_BEDROCK_RUNTIME_ENDPOINT)
    );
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

// converse_handler.py resolves the routed region before the bearer check, so AWS_REGION_NAME never names the host
#[tokio::test]
async fn bearer_stream_uses_row_region() {
    let mut live = live_deployment("converse/test", "", None, &[]);
    live.answer(AWS_REGION_NAME, "us-east-1");
    live.inputs.api_base = String::new();
    live.inputs.api_key = Some(SecretString::from("row-bearer"));
    live.route(Some("eu-west-1"), None, &[]);
    let operation = chat_operation(&live.inputs, true);
    let prepared = Provider::BedrockChat(BedrockChat::Runtime)
        .prepare_with_secrets(&operation, &mut live.inputs, &catalog())
        .await
        .expect("the staged prepare");
    let (url, headers, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(headers.get("authorization").unwrap(), "Bearer row-bearer");
    assert_eq!(
        url,
        "https://bedrock-runtime.eu-west-1.amazonaws.com/model/test/converse-stream"
    );
}

// a dropped aws_region_name never enters optional_params, so the row's own region gives way to AWS_REGION_NAME
#[tokio::test]
async fn dropped_region_reads_environment() {
    let mut live = live_deployment("converse/test", NAMED_REGION, None, &[]);
    live.answer(AWS_REGION_NAME, "eu-west-2");
    live.inputs.api_base = String::new();
    live.inputs.api_key = Some(SecretString::from("row-bearer"));
    live.route(None, None, &["aws_region_name"]);
    let prepared = live.staged().await;
    assert_eq!(
        live.aws_reads(),
        [AWS_REGION_NAME, AWS_REGION, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(
        url,
        "https://bedrock-runtime.eu-west-2.amazonaws.com/model/test/converse"
    );
}

// a row that names no region reads AWS_REGION_NAME per call, even when the variable was set at startup
#[tokio::test]
async fn startup_region_rotates() {
    let startup = [(AWS_REGION_NAME, "us-east-1")];
    let mut live = live_deployment("converse/test", "", None, &startup);
    live.answer(AWS_REGION_NAME, "eu-west-3");
    live.inputs.api_base = String::new();
    live.inputs.api_key = Some(SecretString::from("row-bearer"));
    let prepared = live.staged().await;
    assert_eq!(
        live.aws_reads(),
        [AWS_REGION_NAME, AWS_REGION, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(
        url,
        "https://bedrock-runtime.eu-west-3.amazonaws.com/model/test/converse"
    );
}

// converse_handler.py takes a listed region prefix as aws_region_name, so no region variable is read
#[tokio::test]
async fn prefixed_model_reads_no_region() {
    let mut live = live_deployment("converse/eu-west-1/test", "", None, &[]);
    live.answer(AWS_REGION_NAME, "us-east-1");
    live.inputs.api_base = String::new();
    live.inputs.api_key = Some(SecretString::from("row-bearer"));
    let prepared = live.staged().await;
    assert_eq!(live.aws_reads(), [AWS_BEDROCK_RUNTIME_ENDPOINT]);
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(
        url,
        "https://bedrock-runtime.eu-west-1.amazonaws.com/model/test/converse"
    );
}

// _validate_aws_region_name raises before any get_secret call
#[tokio::test]
async fn invalid_region_reads_nothing() {
    let mut live = live_deployment("converse/test", "", None, &[]);
    live.route(Some("EU_WEST_1"), None, &[]);
    let operation = chat_operation(&live.inputs, false);
    Provider::BedrockChat(BedrockChat::Runtime)
        .credentials(&operation, &mut live.inputs)
        .await
        .expect("the stage leaves the region error to prepare");
    assert!(live.aws_reads().is_empty());
}

// the model family routes this model to Converse, so its region prefix names the region and no region variable is read
#[tokio::test]
async fn implicit_converse_prefix_reads_no_region() {
    let mut live = live_deployment("eu-west-1/openai.gpt-oss-20b-1:0", "", None, &[]);
    live.answer(AWS_REGION_NAME, "us-east-1");
    live.inputs.api_base = String::new();
    live.inputs.api_key = Some(SecretString::from("row-bearer"));
    let operation = chat_operation(&live.inputs, false);
    Provider::BedrockChat(BedrockChat::Runtime)
        .credentials(&operation, &mut live.inputs)
        .await
        .expect("the stage reads");
    assert_eq!(live.aws_reads(), [AWS_BEDROCK_RUNTIME_ENDPOINT]);
}

// _get_aws_region_name validates the AWS_REGION_NAME it read before the bearer or endpoint lookup
#[tokio::test]
async fn invalid_live_region_stops_reads() {
    let mut live = live_deployment("converse/test", "", None, &[]);
    live.answer(AWS_REGION_NAME, "EU_WEST_1");
    live.inputs.api_base = String::new();
    let operation = chat_operation(&live.inputs, false);
    Provider::BedrockChat(BedrockChat::Runtime)
        .credentials(&operation, &mut live.inputs)
        .await
        .expect("the stage leaves the region error to prepare");
    assert_eq!(live.aws_reads(), [AWS_REGION_NAME, AWS_REGION]);
}

// the router removes a caller's endpoint before it merges the row, so the attempt's endpoint is the database row's own
#[tokio::test]
async fn routed_row_endpoint_wins() {
    let mut live = live_deployment("converse/test", NAMED_REGION, None, &[]);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, VAULT_BEARER);
    live.answer(AWS_BEDROCK_RUNTIME_ENDPOINT, "https://reader.example");
    live.inputs.api_base = String::new();
    live.route(None, Some("https://row.example"), &[]);
    let prepared = live.staged().await;
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(url, "https://row.example/model/test/converse");
}

// get_runtime_endpoint reads the secret first, then takes the deployment's own endpoint over it
#[tokio::test]
async fn reads_before_endpoint_choice() {
    let trusted = "      aws_bedrock_runtime_endpoint: https://trusted.example\n";
    let params = format!("{NAMED_REGION}{trusted}");
    let mut live = live_deployment("converse/test", &params, None, &[]);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, VAULT_BEARER);
    live.answer(AWS_BEDROCK_RUNTIME_ENDPOINT, "https://reader.example");
    live.inputs.api_base = String::new();
    let prepared = live.staged().await;
    assert_eq!(
        live.aws_reads(),
        [AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
    let (url, _, _) = signed_call(&live.inputs, prepared).await;
    assert_eq!(url, "https://trusted.example/model/test/converse");
}

// the native chat path and converse_handler.py both take the region the model path names, so no region variable is read
#[rstest]
#[case::native(r#""max_tokens":5"#)]
#[case::converse(r#""top_k":3"#)]
#[tokio::test]
async fn regional_chat_completions_reads_no_region(#[case] fields: &str) {
    let model = "chat_completions/eu-west-1/openai.gpt-oss-20b-1:0";
    let mut live = live_deployment(model, "", None, &[]);
    live.answer(AWS_REGION_NAME, "us-east-1");
    live.inputs.api_base = String::new();
    live.inputs.api_key = Some(SecretString::from("row-bearer"));
    assert_eq!(
        stage_fields(&mut live, fields).await,
        [AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
}

// the model path's region is validated in place of the session region, so an invalid AWS_DEFAULT_REGION stops no read
#[tokio::test]
async fn prefix_region_skips_session_region() {
    let startup = [("AWS_DEFAULT_REGION", "EU_WEST_1")];
    let mut live = live_deployment("converse/eu-west-1/test", "", None, &startup);
    live.answer(AWS_BEARER_TOKEN_BEDROCK, VAULT_BEARER);
    live.answer(AWS_BEDROCK_RUNTIME_ENDPOINT, "https://reader.example");
    live.inputs.api_base = String::new();
    assert_eq!(
        stage_fields(&mut live, r#""max_tokens":5"#).await,
        [AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
}

// the Invoke route pops model_id before _get_aws_region_name, so the model ARN's region wins over an invalid AWS_REGION_NAME
#[tokio::test]
async fn invoke_arn_region_ignores_model_id() {
    let model = "invoke/arn:aws:bedrock:eu-west-1:123456789012:application-inference-profile/abc";
    let mut live = live_deployment(model, "", None, &[]);
    live.answer(AWS_REGION_NAME, "EU_WEST_1");
    live.inputs.api_base = String::new();
    assert_eq!(
        stage_fields(&mut live, r#""model_id":"alternate""#).await,
        [
            AWS_REGION_NAME,
            AWS_REGION,
            AWS_BEARER_TOKEN_BEDROCK,
            AWS_BEDROCK_RUNTIME_ENDPOINT
        ]
    );
}

// a startup call keeps the settings the stage resolved, so prepare and decode borrow them
#[tokio::test]
async fn startup_stage_keeps_settings() {
    let mut live = live_deployment("converse/test", NAMED_REGION, None, &[]);
    live.inputs.api_base = String::new();
    stage_fields(&mut live, r#""max_tokens":5"#).await;
    let staged = live.inputs.aws_environment.as_ref();
    let keys = staged.and_then(|read| read.attempt_keys.as_ref());
    let resolved = keys.and_then(|attempt| attempt.resolved.as_ref());
    assert_eq!(
        resolved.and_then(|settings| settings.region_name.as_deref()),
        Some("us-east-1")
    );
}

// get_llm_provider strips converse_like/ and routes the rest, so the native path's region stands and an invalid AWS_REGION_NAME stops no read
#[tokio::test]
async fn converse_like_chat_completions_region() {
    let model = "converse_like/chat_completions/eu-west-1/openai.gpt-oss-20b-1:0";
    let mut live = live_deployment(model, "", None, &[]);
    live.answer(AWS_REGION_NAME, "EU_WEST_1");
    live.inputs.api_base = String::new();
    assert_eq!(
        stage_fields(&mut live, r#""max_tokens":5"#).await,
        [AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
}

const DROP_TOKEN: &str = r#""additional_drop_params":["aws_session_token"]"#;
const KEEP_TOKEN: &str = r#""max_tokens":5"#;

// stages and signs one call that sends these fields, and answers the session token it signed with
async fn signed_token(live: &mut Live, fields: &str) -> Option<String> {
    stage_fields(live, fields).await;
    let prepared = prepare(&live.inputs, false);
    let (_, headers, _) = signed_call(&live.inputs, prepared).await;
    let authorization = headers.get("authorization").unwrap().to_str().unwrap();
    assert!(
        authorization.contains("Credential=row-access/"),
        "{authorization}"
    );
    let sent = headers.get("x-amz-security-token");
    sent.map(|value| value.to_str().unwrap().to_owned())
}

// every stage rebuilds the startup row's keys from its own drop list, so two calls on one deployment sign in either order
#[rstest]
#[case::drop_then_keep(DROP_TOKEN, KEEP_TOKEN, None, Some("row-token"))]
#[case::keep_then_drop(KEEP_TOKEN, DROP_TOKEN, Some("row-token"), None)]
#[tokio::test]
async fn startup_drop_skips_session_token(
    #[case] first: &str,
    #[case] second: &str,
    #[case] first_token: Option<&str>,
    #[case] second_token: Option<&str>,
) {
    let keys = "      aws_access_key_id: row-access\n      aws_secret_access_key: row-key\n      aws_session_token: row-token\n";
    let params = format!("{NAMED_REGION}{keys}");
    let mut live = live_deployment("converse/test", &params, None, &[]);
    live.inputs.api_base = String::new();
    assert_eq!(signed_token(&mut live, first).await.as_deref(), first_token);
    assert_eq!(
        signed_token(&mut live, second).await.as_deref(),
        second_token
    );
}
