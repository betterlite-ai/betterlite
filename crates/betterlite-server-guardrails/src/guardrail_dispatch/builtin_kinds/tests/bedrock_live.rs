use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_bedrock::aws_endpoints::live_reads::{
    AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT, AWS_REGION, AWS_REGION_NAME,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::{LakeraServer, fixture_server, prompt_request};
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{caller, install, runtime};

const PASSING_SCAN: &str = r#"{"action":"NONE","usage":{"textUnits":1}}"#;
const NAMED_REGION: &str = r#","aws_region_name":"us-west-2""#;

struct LiveBedrock {
    guardrail: Arc<LiveGuardrail>,
    reader: Arc<RecordingReader>,
    server: LakeraServer,
}

impl LiveBedrock {
    // the AWS names this guardrail asked the manager for, in order; other secret reads of the hook stay out
    fn aws_reads(&self) -> Vec<String> {
        let reads = self.reader.reads.lock().unwrap();
        reads
            .iter()
            .filter(|name| name.starts_with("AWS_"))
            .cloned()
            .collect()
    }

    fn answer(&self, name: &str, value: &str) {
        let mut answers = self.reader.answers.lock().unwrap();
        answers.insert(name.to_owned(), value.to_owned());
    }

    async fn scan(&self, data: &mut BTreeMap<String, GuardrailValue>) {
        self.guardrail
            .pre_call(&caller(), data, "completion")
            .await
            .expect("the passing scan returns the request");
    }
}

// only the manager holds the bearer and the runtime endpoint, so a scan that reaches the mock read both through ClassPorts' LiveSecrets
async fn live_bedrock(id: &str, region: &str) -> LiveBedrock {
    let server = fixture_server(PASSING_SCAN).await;
    let reader = Arc::new(RecordingReader::default());
    let mut class_ports = ports();
    class_ports.secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let (held, store) = runtime(class_ports);
    let params = format!(
        r#"{{"guardrail":"bedrock","mode":"pre_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1"{region}}}"#
    );
    install(&held, id, &params).await;
    let guardrail = GuardrailClasses::new(held, store).live(id).await.unwrap();
    let live = LiveBedrock {
        guardrail,
        reader,
        server,
    };
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "vault-bearer");
    live.answer(AWS_BEDROCK_RUNTIME_ENDPOINT, &live.server.base);
    live
}

#[tokio::test]
async fn bedrock_live_sends_the_managed_bearer_and_follows_a_rotated_one() {
    let live = live_bedrock("bedrock-live-bearer", NAMED_REGION).await;
    live.scan(&mut prompt_request("first prompt")).await;
    live.answer(AWS_BEARER_TOKEN_BEDROCK, "rotated-bearer");
    live.scan(&mut prompt_request("second prompt")).await;
    assert_eq!(
        live.server.authorizations(),
        ["Bearer vault-bearer", "Bearer rotated-bearer"]
    );
}

#[tokio::test]
async fn bedrock_live_reads_no_bearer_for_a_request_api_key() {
    let live = live_bedrock("bedrock-live-request-key", NAMED_REGION).await;
    let mut data = prompt_request("keyed prompt");
    data.insert(
        "api_key".to_owned(),
        GuardrailValue::Text("request-key".to_owned()),
    );
    live.scan(&mut data).await;
    assert_eq!(live.aws_reads(), [AWS_BEDROCK_RUNTIME_ENDPOINT]);
    assert_eq!(live.server.authorizations(), ["Bearer request-key"]);
}

#[tokio::test]
async fn bedrock_live_reads_the_region_names_only_when_the_guardrail_names_none() {
    let named = live_bedrock("bedrock-live-named-region", NAMED_REGION).await;
    named.scan(&mut prompt_request("named region")).await;
    assert_eq!(
        named.aws_reads(),
        [AWS_BEARER_TOKEN_BEDROCK, AWS_BEDROCK_RUNTIME_ENDPOINT]
    );
    let unnamed = live_bedrock("bedrock-live-unnamed-region", "").await;
    unnamed.scan(&mut prompt_request("unnamed region")).await;
    assert_eq!(
        unnamed.aws_reads(),
        [
            AWS_BEARER_TOKEN_BEDROCK,
            AWS_REGION_NAME,
            AWS_REGION,
            AWS_BEDROCK_RUNTIME_ENDPOINT
        ]
    );
}

#[tokio::test]
async fn bedrock_live_posts_to_the_managed_runtime_endpoint() {
    let live = live_bedrock("bedrock-live-endpoint", NAMED_REGION).await;
    live.scan(&mut prompt_request("routed prompt")).await;
    assert_eq!(live.server.requests(), 1);
}

#[tokio::test]
async fn bedrock_live_reads_in_the_batch_entry_as_in_the_scan() {
    let live = live_bedrock("bedrock-live-entries", NAMED_REGION).await;
    let LiveGuardrail::Vendor(hook) = live.guardrail.as_ref() else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    let inputs = GuardrailApiInputs {
        texts: Some(vec!["batch text".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    };
    let mut data = BTreeMap::new();
    hook.apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .expect("the batch scan passes");
    live.scan(&mut prompt_request("scanned prompt")).await;
    assert_eq!(
        live.aws_reads(),
        [
            AWS_BEARER_TOKEN_BEDROCK,
            AWS_BEDROCK_RUNTIME_ENDPOINT,
            AWS_BEARER_TOKEN_BEDROCK,
            AWS_BEDROCK_RUNTIME_ENDPOINT
        ]
    );
    assert_eq!(
        live.server.authorizations(),
        ["Bearer vault-bearer", "Bearer vault-bearer"]
    );
}
