#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

use crate::aws_endpoints::live_reads::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_REGION, AWS_REGION_NAME,
    AwsReadError,
};
use crate::count_call::counter::{BedrockTokenCounter, CountTokensDeployment};
use crate::count_call::error::CountCallError;
use crate::count_call::factory::BedrockModelInfo;
use crate::count_call::handler::BedrockCountTokensHandler;
use crate::count_call::record::processing_record;

use super::support::{
    FixtureCredentials, Reply, Script, call, deployment, header, json, user_messages,
};

const TOKEN_PATH: &str = "/model/anthropic.claude-3-5-sonnet-20241022-v2%3A0/count-tokens";

type Counter = BedrockTokenCounter<BedrockCountTokensHandler<Script, FixtureCredentials>>;

struct Live {
    reader: Arc<RecordingReader>,
    info: BedrockModelInfo,
}

impl Live {
    fn answering(pairs: &[(&str, &str)]) -> Self {
        let reader = Arc::new(RecordingReader::default());
        let live = Self {
            info: BedrockModelInfo {
                session_region: None,
                secrets: live_with_reader(
                    Arc::clone(&reader),
                    None,
                    Arc::new(AsyncMutex::new(BTreeMap::new())),
                ),
            },
            reader,
        };
        for (name, value) in pairs {
            live.answer(name, value);
        }
        live
    }

    fn answer(&self, name: &str, value: &str) {
        self.reader
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), value.to_owned());
    }

    fn reads(&self) -> Vec<String> {
        self.reader
            .reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn counter(&self, transport: &Script) -> Counter {
        self.info.get_token_counter(
            transport.clone(),
            FixtureCredentials::new("AKIDLIVE", "live-secret-key", None),
        )
    }

    // one count over a fresh counter; the transport keeps what the handler sent
    async fn count(&self, params: Option<&CountTokensDeployment>) -> Script {
        let transport = Script::replying(Reply::ok(r#"{"inputTokens": 3}"#));
        let messages = user_messages();
        let outcome = self
            .counter(&transport)
            .count_tokens(&call(&messages, params))
            .await
            .expect("a count answer");
        assert!(!outcome.error, "{outcome:?}");
        transport
    }
}

fn authorization(transport: &Script) -> String {
    let sent = transport.request();
    header(&sent, "authorization")
        .expect("an authorization header")
        .to_owned()
}

#[tokio::test]
async fn live_count_reads_the_four_names_in_the_handler_order() {
    let live = Live::answering(&[(AWS_BEARER_TOKEN_BEDROCK, "vault-count-bearer")]);
    let transport = live.count(None).await;
    assert_eq!(
        live.reads(),
        [
            AWS_REGION_NAME,
            AWS_REGION,
            AWS_BEDROCK_RUNTIME_ENDPOINT,
            AWS_BEARER_TOKEN_BEDROCK
        ]
    );
    assert_eq!(authorization(&transport), "Bearer vault-count-bearer");
}

#[tokio::test]
async fn live_count_a_named_region_reads_no_region_name() {
    let live = Live::answering(&[(AWS_BEARER_TOKEN_BEDROCK, "vault-count-bearer")]);
    let params = deployment(&[("aws_region_name", Json::Text("eu-west-1".to_owned()))]);
    live.count(Some(&params)).await;
    assert_eq!(
        live.reads(),
        [AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_BEARER_TOKEN_BEDROCK]
    );
}

#[tokio::test]
async fn live_count_an_api_key_reads_no_bearer_name() {
    let live = Live::answering(&[(AWS_BEARER_TOKEN_BEDROCK, "vault-count-bearer")]);
    let params = deployment(&[("api_key", Json::Text("own-key".to_owned()))]);
    let transport = live.count(Some(&params)).await;
    assert_eq!(
        live.reads(),
        [AWS_REGION_NAME, AWS_REGION, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
    assert_eq!(authorization(&transport), "Bearer own-key");
}

#[tokio::test]
async fn live_count_the_reader_endpoint_is_the_count_base() {
    let live = Live::answering(&[
        (AWS_BEDROCK_RUNTIME_ENDPOINT, "https://reader.example"),
        (AWS_BEARER_TOKEN_BEDROCK, "vault-count-bearer"),
    ]);
    let transport = live.count(None).await;
    assert_eq!(
        transport.request().url,
        format!("https://reader.example{TOKEN_PATH}")
    );
}

#[tokio::test]
async fn live_count_a_changed_answer_reaches_the_next_count() {
    let live = Live::answering(&[(AWS_BEARER_TOKEN_BEDROCK, "first-bearer")]);
    let first = live.count(None).await;
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "rotated-bearer");
    let second = live.count(None).await;
    assert_eq!(authorization(&first), "Bearer first-bearer");
    assert_eq!(authorization(&second), "Bearer rotated-bearer");
}

#[tokio::test]
async fn live_count_empty_messages_read_nothing() {
    let live = Live::answering(&[(AWS_BEARER_TOKEN_BEDROCK, "vault-count-bearer")]);
    let transport = Script::replying(Reply::ok(r#"{"inputTokens": 3}"#));
    let messages = json("[]");
    let outcome = live
        .counter(&transport)
        .count_tokens(&call(&messages, None))
        .await;
    assert!(outcome.is_none());
    assert!(live.reads().is_empty());
    assert!(transport.requests().is_empty());
}

// no reader in the fixtures can fail a read, so the record is built from the error the read answers
#[test]
fn live_count_a_read_failure_is_the_500_processing_record() {
    let error = CountCallError::Secret(AwsReadError {
        name: AWS_BEARER_TOKEN_BEDROCK,
        source: SecretLookupError::CircleCiTokenMissing,
    });
    assert_eq!(
        error.to_string(),
        "the secret AWS_BEARER_TOKEN_BEDROCK could not be read"
    );
    let record = processing_record(&error).expect("the processing record");
    assert_eq!(record.error.status_code, 500);
}
