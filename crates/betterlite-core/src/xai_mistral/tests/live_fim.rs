#![cfg(test)]
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::sections::codestral_credentials::Settings;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;

use crate::dispatch::tests::support::deployment;
use crate::operation::text_completion::TextCompletionCallInput;
use crate::xai_mistral::fim as codestral_fim;
use crate::xai_mistral::fim::FimSources;

use super::{fim_prompts, fim_server, finish_server, proxied_client};

const WIRE: &str = r#"{"id":"cmpl-fixed","created":42,"choices":[{"index":0,"message":{"content":"hi"},"finish_reason":"stop"}]}"#;

// one FIM call with the deployment's passed key over the sources, answering the request head the upstream saw
async fn sent_head(passed: Option<&str>, sources: FimSources<'_>) -> String {
    let (server, url) = fim_server("200 OK", &[("content-type", "application/json")], WIRE);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    target.api_key = passed.map(SecretString::from);
    let input = CompletionRequest::parse(br#"{"prompt":"before"}"#).expect("the FIM request");
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        sources,
    )
    .await
    .expect("the FIM call answers");
    finish_server(server).await.head
}

fn answer(reader: &RecordingReader, key: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("CODESTRAL_API_KEY"), key.to_owned());
}

fn asked(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// main.py's FIM key chain: the passed key, litellm.api_key, then get_secret("CODESTRAL_API_KEY"), asked only when both are unset or empty
#[rstest]
#[case::manager(None, None, "Bearer vault-codestral-key", &["CODESTRAL_API_KEY"])]
#[case::empty_passed_key(Some(""), None, "Bearer vault-codestral-key", &["CODESTRAL_API_KEY"])]
#[case::passed_key(Some("passed-key"), Some("litellm-key"), "Bearer passed-key", &[])]
#[case::litellm_key(None, Some("litellm-key"), "Bearer litellm-key", &[])]
#[tokio::test]
async fn live_fim_reads_the_key_chain_in_order(
    #[case] passed: Option<&str>,
    #[case] litellm: Option<&str>,
    #[case] bearer: &str,
    #[case] names: &[&str],
) {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "vault-codestral-key");
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let settings = Settings {
        global_base: None,
        api_key: litellm.map(SecretString::from),
    };
    let sources = FimSources {
        settings: &settings,
        secrets: &secrets,
    };

    let head = sent_head(passed, sources).await;

    assert!(head.contains(bearer), "{head}");
    assert_eq!(asked(&reader), names);
}

// a manager answer that changes between calls reaches the next FIM request
#[tokio::test]
async fn live_fim_reads_a_rotated_manager_key_on_the_next_call() {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let settings = Settings::default();
    let sources = FimSources {
        settings: &settings,
        secrets: &secrets,
    };

    answer(&reader, "vault-key-one");
    let first = sent_head(None, sources).await;
    answer(&reader, "vault-key-two");
    let second = sent_head(None, sources).await;

    assert!(first.contains("Bearer vault-key-one"), "{first}");
    assert!(second.contains("Bearer vault-key-two"), "{second}");
    assert_eq!(asked(&reader), ["CODESTRAL_API_KEY", "CODESTRAL_API_KEY"]);
}
