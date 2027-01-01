#![cfg(test)]

use super::bindings::finish_server;
use super::{
    Audio, AudioError, ChatDeployment, Config, ConfigLoader, IndexMap, MINIMUM_CUSTOM_KEY_LENGTH,
    OpenAiDefaults, ProxiedClient, ProxyPolicy, ProxyTrust, Redactor, SpeechOptions, SpeechRequest,
    audio_clip, transcription_server,
};
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, manager};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

const STARTUP: &[(&str, &str)] = &[
    ("XAI_API_KEY", "startup-xai"),
    ("XAI_API_BASE", "http://startup.invalid"),
    ("MISTRAL_API_KEY", "startup-mistral"),
];

fn pairs(list: &[(&str, &str)]) -> BTreeMap<String, String> {
    list.iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// a row the config loaded over the startup copies, aimed at the listener, with the reader behind the live lookup
fn row(model: &str, server: &Serving, litellm: &str) -> (Config, ChatDeployment) {
    let yaml = format!(
        "model_list:\n  - model_name: voice\n    litellm_params: {{model: {model}, api_base: 'http://{}/v1'}}\n{litellm}",
        server.address
    );
    let config = ConfigLoader {
        lookup: pairs(STARTUP),
    }
    .load(&yaml)
    .unwrap();
    let entry = config.model_list.first().unwrap();
    let mut deployment = ChatDeployment::resolve(entry, &OpenAiDefaults::default()).unwrap();
    deployment.api_key = None;
    (config, deployment)
}

fn live(reader: &Arc<RecordingReader>, hosted: &[&str], map: &[(&str, &str)]) -> LiveSecrets {
    let names = hosted.iter().map(|name| (*name).to_owned()).collect();
    let environment = Arc::new(AsyncMutex::new(pairs(map)));
    live_with_reader(Arc::clone(reader), Some(names), environment)
}

async fn transcribe(config: &Config, deployment: &ChatDeployment, secrets: &LiveSecrets) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let audio = Audio::bind(&client, &redactor, config, deployment, secrets);
    let data = serde_json::from_str(r#"{"language":"en"}"#).unwrap();
    audio.transcribe(&data, &audio_clip()).await.unwrap();
}

#[tokio::test]
async fn live_audio_grok_sends_the_hosted_key_over_the_startup_copy() {
    let server = transcription_server();
    let (config, deployment) = row("xai/grok-stt", &server, "");
    let reader = manager(&[("XAI_API_KEY", "vault-xai")]);
    transcribe(&config, &deployment, &live(&reader, &["XAI_API_KEY"], &[])).await;
    let sent = finish_server(server).await;
    assert!(sent.head.contains("Bearer vault-xai"), "{}", sent.head);
    assert!(sent.line.starts_with("POST /v1/stt "));
    assert_eq!(asked(&reader), ["XAI_API_KEY"]);
}

#[rstest]
#[case::xai_key("litellm_settings: {xai_key: configured}", None, "Bearer configured")]
#[case::deployment_key("", Some("row-key"), "Bearer row-key")]
#[tokio::test]
async fn live_audio_grok_held_key_leaves_the_variable_unasked(
    #[case] litellm: &str,
    #[case] key: Option<&str>,
    #[case] expected: &str,
) {
    let server = transcription_server();
    let (config, mut deployment) = row("xai/grok-stt", &server, litellm);
    deployment.api_key = key.map(SecretString::from);
    let reader = manager(&[("XAI_API_KEY", "vault-xai")]);
    transcribe(&config, &deployment, &live(&reader, &["XAI_API_KEY"], &[])).await;
    let sent = finish_server(server).await;
    assert!(sent.head.contains(expected), "{}", sent.head);
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_audio_grok_empty_base_reads_the_live_map_base() {
    let server = transcription_server();
    let (config, mut deployment) = row("xai/grok-stt", &server, "");
    deployment.api_base.clear();
    deployment.api_key = Some(SecretString::from("row-key"));
    let base = format!("http://{}", server.address);
    let reader = manager(&[]);
    let secrets = live(
        &reader,
        &["XAI_API_KEY"],
        &[("XAI_API_BASE", base.as_str())],
    );
    transcribe(&config, &deployment, &secrets).await;
    let sent = finish_server(server).await;
    assert!(sent.line.starts_with("POST /v1/stt "), "{}", sent.line);
    assert!(sent.head.contains("Bearer row-key"));
    assert!(asked(&reader).is_empty());
}

fn speech_server() -> Serving {
    let body = r#"{"audio_data":"YWJj"}"#;
    serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap()
}

async fn speak(config: &Config, deployment: &ChatDeployment, secrets: &LiveSecrets) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let audio = Audio::bind(&client, &redactor, config, deployment, secrets);
    let options = SpeechOptions {
        response_format: None,
        speed: None,
        instructions: None,
        extra_headers: IndexMap::new(),
    };
    let request = SpeechRequest {
        input: "hello",
        model: "voice",
        voice: "alloy",
        options: &options,
    };
    audio.speak(request).await.unwrap();
}

// speech's `api_key or` falls through an empty key, while transcription's `is None` keeps it
#[rstest]
#[case::speech_unset(true, None, "Bearer vault-mistral", &["MISTRAL_API_KEY"])]
#[case::speech_empty(true, Some(""), "Bearer vault-mistral", &["MISTRAL_API_KEY"])]
#[case::speech_held(true, Some("row-key"), "Bearer row-key", &[])]
#[case::voxtral_unset(false, None, "Bearer vault-mistral", &["MISTRAL_API_KEY"])]
#[case::voxtral_empty(false, Some(""), "Bearer ", &[])]
#[case::voxtral_held(false, Some("row-key"), "Bearer row-key", &[])]
#[tokio::test]
async fn live_audio_voxtral_reads_the_key_only_without_one(
    #[case] speech: bool,
    #[case] key: Option<&str>,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let server = if speech {
        speech_server()
    } else {
        transcription_server()
    };
    let model = if speech {
        "mistral/voice"
    } else {
        "mistral/voxtral"
    };
    let (config, mut deployment) = row(model, &server, "");
    deployment.api_key = key.map(SecretString::from);
    let reader = manager(&[("MISTRAL_API_KEY", "vault-mistral")]);
    let secrets = live(&reader, &["MISTRAL_API_KEY"], &[]);
    if speech {
        speak(&config, &deployment, &secrets).await;
    } else {
        transcribe(&config, &deployment, &secrets).await;
    }
    let sent = finish_server(server).await;
    assert!(sent.head.contains(expected), "{}", sent.head);
    assert!(!sent.head.contains("startup-mistral"));
    assert_eq!(sent.head.contains("vault-mistral"), !reads.is_empty());
    assert_eq!(asked(&reader), reads);
}

#[test]
fn live_audio_secret_failure_is_a_500_naming_the_variable() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: voice\n    litellm_params: {model: xai/grok-stt}")
    .unwrap();
    let entry = config.model_list.first().unwrap();
    let deployment = ChatDeployment::resolve(entry, &OpenAiDefaults::default()).unwrap();
    let secrets = live(&manager(&[]), &[], &[]);
    let audio = Audio::bind(&client, &redactor, &config, &deployment, &secrets);
    let error = AudioError::Secret {
        name: "XAI_API_KEY",
        source: SecretLookupError::GoogleOidcFailed,
    };
    let failure = audio.failure(&error);
    assert_eq!(failure.code, "500");
    assert_eq!(
        failure.message,
        "XAI_API_KEY could not be read through the secret lookup"
    );
}
