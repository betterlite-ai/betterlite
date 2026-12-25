#![cfg(test)]

use std::sync::Arc;

use betterlite_context::non_default_params::Params;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::super::configs::{ResponsesConfigs, ResponsesProviderConfig};
use super::configs::{names, request, runtime};
use crate::api::responses_create::deps::CreateConfigFactory as _;
use crate::api::responses_create_http::config::{CreateConfig as _, CreateParams, Headers};
use crate::api::subscription_dispatch::SubscriptionRuntime;

// the configs over a recording Vault manager limited to hosted_keys, with the live map under it
struct Live {
    reader: Arc<RecordingReader>,
    secrets: LiveSecrets,
    subscription: SubscriptionRuntime,
}

fn recorded(answers: &[(&str, &str)], hosted_keys: Option<&[&str]>, map: &[(&str, &str)]) -> Live {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(names(answers));
    let secrets = live_with_reader(
        Arc::clone(&reader),
        hosted_keys.map(|keys| keys.iter().map(|key| (*key).to_owned()).collect()),
        Arc::new(AsyncMutex::new(names(map))),
    );
    Live {
        reader,
        secrets,
        subscription: runtime(),
    }
}

impl Live {
    fn configs(&self) -> ResponsesConfigs<'_> {
        ResponsesConfigs {
            secrets: &self.secrets,
            subscription: &self.subscription,
            copilot_native: false,
            normalize: Ok,
        }
    }

    fn reads(&self) -> Vec<String> {
        self.reader.reads.lock().unwrap().clone()
    }

    fn answer(&self, name: &str, value: &str) {
        self.reader
            .answers
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.to_owned());
    }
}

async fn authorization(config: &ResponsesProviderConfig<'_>, params: &CreateParams) -> String {
    let headers = config
        .validate_environment(Headers::new(), "test-model", params)
        .await
        .unwrap();
    headers["Authorization"].clone()
}

fn call_key(key: &str) -> CreateParams {
    CreateParams {
        api_base: None,
        api_key: Some(SecretString::from(key)),
        ssl_verify: None,
        extra: Params::new(),
    }
}

fn call_base(base: &str) -> CreateParams {
    CreateParams {
        api_base: Some(base.to_owned()),
        api_key: None,
        ssl_verify: None,
        extra: Params::new(),
    }
}

#[tokio::test]
async fn live_openai_key_is_the_readers_answer_over_the_map() {
    let live = recorded(
        &[("OPENAI_API_KEY", "sk-vault")],
        Some(&["OPENAI_API_KEY"]),
        &[("OPENAI_API_KEY", "sk-map")],
    );
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let bearer = authorization(&openai, &CreateParams::default()).await;
    assert_eq!(bearer, "Bearer sk-vault");
    assert_eq!(live.reads(), ["OPENAI_API_KEY"]);
}

#[tokio::test]
async fn live_a_call_key_reads_no_name() {
    let live = recorded(&[("OPENAI_API_KEY", "sk-vault")], None, &[]);
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let bearer = authorization(&openai, &call_key("sk-call")).await;
    assert_eq!(bearer, "Bearer sk-call");
    let hosted = configs.create_config(&request("hosted_vllm")).unwrap();
    let vllm = authorization(&hosted, &call_key("vllm-call")).await;
    assert_eq!(vllm, "Bearer vllm-call");
    assert!(live.reads().is_empty());
}

#[tokio::test]
async fn live_an_empty_call_key_still_reads_the_name() {
    let live = recorded(&[("OPENAI_API_KEY", "sk-vault")], None, &[]);
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let bearer = authorization(&openai, &call_key("")).await;
    assert_eq!(bearer, "Bearer sk-vault");
    assert_eq!(live.reads(), ["OPENAI_API_KEY"]);
}

#[tokio::test]
async fn live_openai_bases_are_read_in_order_and_the_map_answers() {
    let live = recorded(&[], None, &[("OPENAI_API_BASE", "https://map.test/v1")]);
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let url = openai.complete_url(&CreateParams::default()).await.unwrap();
    assert_eq!(url, "https://map.test/v1/responses");
    assert_eq!(live.reads(), ["OPENAI_BASE_URL", "OPENAI_API_BASE"]);
}

#[tokio::test]
async fn live_the_first_openai_base_stops_the_reads() {
    let live = recorded(&[("OPENAI_BASE_URL", "https://vault.test/v1")], None, &[]);
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let url = openai.complete_url(&CreateParams::default()).await.unwrap();
    assert_eq!(url, "https://vault.test/v1/responses");
    assert_eq!(live.reads(), ["OPENAI_BASE_URL"]);
}

#[tokio::test]
async fn live_a_call_base_reads_no_base() {
    let live = recorded(&[("OPENAI_BASE_URL", "https://vault.test/v1")], None, &[]);
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let params = call_base("https://call.test/v1");
    let url = openai.complete_url(&params).await.unwrap();
    assert_eq!(url, "https://call.test/v1/responses");
    let hosted = configs.create_config(&request("hosted_vllm")).unwrap();
    let vllm = hosted.complete_url(&params).await.unwrap();
    assert_eq!(vllm, "https://call.test/v1/responses");
    assert!(live.reads().is_empty());
}

#[tokio::test]
async fn live_hosted_vllm_with_no_key_answer_sends_the_placeholder() {
    let live = recorded(&[], None, &[]);
    let configs = live.configs();
    let hosted = configs.create_config(&request("hosted_vllm")).unwrap();
    let bearer = authorization(&hosted, &CreateParams::default()).await;
    assert_eq!(bearer, "Bearer fake-api-key");
    assert_eq!(live.reads(), ["HOSTED_VLLM_API_KEY"]);
}

#[tokio::test]
async fn live_hosted_vllm_reads_its_key_and_base() {
    let live = recorded(
        &[
            ("HOSTED_VLLM_API_KEY", "vllm-vault"),
            ("HOSTED_VLLM_API_BASE", "https://vllm.vault"),
        ],
        None,
        &[("HOSTED_VLLM_API_KEY", "vllm-map")],
    );
    let configs = live.configs();
    let hosted = configs.create_config(&request("hosted_vllm")).unwrap();
    let params = CreateParams::default();
    assert_eq!(authorization(&hosted, &params).await, "Bearer vllm-vault");
    let url = hosted.complete_url(&params).await.unwrap();
    assert_eq!(url, "https://vllm.vault/v1/responses");
    assert_eq!(
        live.reads(),
        ["HOSTED_VLLM_API_KEY", "HOSTED_VLLM_API_BASE"]
    );
}

#[tokio::test]
async fn live_prism_reads_its_key_and_base_names() {
    let live = recorded(
        &[
            ("PRISM_API_KEY", "prism-vault"),
            ("PRISM_API_BASE", "https://prism.vault/v1/"),
        ],
        None,
        &[("PRISM_API_KEY", "prism-map")],
    );
    let configs = live.configs();
    let prism = configs.create_config(&request("prism")).unwrap();
    let params = CreateParams::default();
    assert_eq!(authorization(&prism, &params).await, "Bearer prism-vault");
    let url = prism.complete_url(&params).await.unwrap();
    assert_eq!(url, "https://prism.vault/v1/responses");
    assert_eq!(live.reads(), ["PRISM_API_KEY", "PRISM_API_BASE"]);
}

#[tokio::test]
async fn live_a_changed_answer_reaches_the_next_call() {
    let live = recorded(&[("OPENAI_API_KEY", "sk-first")], None, &[]);
    let configs = live.configs();
    let openai = configs.create_config(&request("openai")).unwrap();
    let params = CreateParams::default();
    assert_eq!(authorization(&openai, &params).await, "Bearer sk-first");
    live.answer("OPENAI_API_KEY", "sk-second");
    assert_eq!(authorization(&openai, &params).await, "Bearer sk-second");
    assert_eq!(live.reads(), ["OPENAI_API_KEY", "OPENAI_API_KEY"]);
}

#[rstest]
#[case::openai("openai", 3)]
#[case::hosted_vllm("hosted_vllm", 2)]
#[case::prism("prism", 2)]
#[tokio::test]
async fn live_no_config_reads_the_organization(#[case] provider: &str, #[case] read_count: usize) {
    let live = recorded(
        &[("OPENAI_ORGANIZATION", "org-vault")],
        None,
        &[("HOSTED_VLLM_API_BASE", "https://vllm.test")],
    );
    let configs = live.configs();
    let config = configs.create_config(&request(provider)).unwrap();
    let params = CreateParams::default();
    let headers = config
        .validate_environment(Headers::new(), "test-model", &params)
        .await
        .unwrap();
    assert!(!headers.contains_key("OpenAI-Organization"));
    config.complete_url(&params).await.unwrap();
    let reads = live.reads();
    assert!(!reads.iter().any(|name| name == "OPENAI_ORGANIZATION"));
    assert_eq!(reads.len(), read_count);
}
