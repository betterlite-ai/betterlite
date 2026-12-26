#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag as Tag;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::SecretString;

use super::audio::{Recorder, clip, input};
use super::deployment;
use crate::compatible_providers::tests::live_credentials::config;
use crate::compatible_providers_m_z::audio::{AudioError, exception, transcribe};
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};

const OVH: &str = "OVHCLOUD_API_KEY";
const SCW: &str = "SCW_SECRET_KEY";

const NO_SETTINGS: &str = "model_list: []\n";
const KEYLESS: &str = r#"{"model":"whisper","api_base":"https://audio.test/v1/","timeout":8}"#;
const KEYED: &str = r#"{"model":"whisper","api_key":"sk-deployment","api_base":"https://audio.test/v1/","timeout":8}"#;

fn audio_entry(params: &str, runtime: &Arc<RegionalRuntime>) -> Deployment {
    let mut entry = Deployment::from_params(serde_json::from_str(params).expect("the params"))
        .expect("the deployment");
    entry.regional = Some(Arc::clone(runtime));
    entry
}

// one transcription over the local transport, which asserts the Authorization header it receives
async fn transcribed(tag: Tag, entry: &Deployment, authorization: &'static str) {
    let transport = Recorder {
        status: 200,
        authorization,
    };
    transcribe(tag, entry, &input(&clip()), &transport)
        .await
        .expect("the transcription");
}

#[tokio::test]
async fn live_audio_ovhcloud_sends_the_manager_key_and_a_rotated_one_reaches_the_next_call() {
    let reader = manager(&[(OVH, "vault-one")]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        Some(vec![OVH.to_owned()]),
        BTreeMap::from([(OVH.to_owned(), String::from("stale"))]),
    );
    let entry = audio_entry(KEYLESS, &runtime);

    transcribed(Tag::OVHCloud, &entry, "Bearer vault-one").await;
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(OVH.to_owned(), String::from("vault-two"));
    transcribed(Tag::OVHCloud, &entry, "Bearer vault-two").await;

    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    transcribed(Tag::OVHCloud, &entry, "Bearer None").await;
    assert_eq!(asked(&reader), [OVH, OVH, OVH]);
}

#[tokio::test]
async fn live_audio_a_deployment_key_leaves_the_ovhcloud_variable_unasked() {
    let reader = manager(&[(OVH, "vault-one")]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        Some(vec![OVH.to_owned()]),
        BTreeMap::new(),
    );

    let mut entry = audio_entry(KEYED, &runtime);
    transcribed(Tag::OVHCloud, &entry, "Bearer sk-deployment").await;
    entry.api_key = Some(SecretString::from(""));
    transcribed(Tag::OVHCloud, &entry, "Bearer ").await;

    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_audio_scaleway_reads_the_live_map_on_every_call() {
    let reader = manager(&[(SCW, "vault-scaleway")]);
    let environment = BTreeMap::from([(SCW.to_owned(), String::from("map-one"))]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        Some(vec![OVH.to_owned()]),
        environment,
    );
    let entry = audio_entry(KEYLESS, &runtime);

    transcribed(Tag::Scaleway, &entry, "Bearer map-one").await;
    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(SCW.to_owned(), String::from("map-two"));
    transcribed(Tag::Scaleway, &entry, "Bearer map-two").await;

    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_audio_scaleway_empty() {
    let reader = manager(&[(SCW, "unused")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = audio_entry(KEYLESS, &runtime);
    call.api_key = Some(SecretString::from(""));
    let transport = Recorder {
        status: 200,
        authorization: "unused",
    };
    let error = transcribe(Tag::Scaleway, &call, &input(&clip()), &transport)
        .await
        .unwrap_err();
    assert!(matches!(error, AudioError::Scaleway(source) if source.status_code == 401));
    assert!(asked(&reader).is_empty());
}

#[test]
fn live_audio_lookup_error() {
    let failure = AudioError::Secret {
        name: SCW,
        source: SecretLookupError::EnvironmentVariableMissing {
            name: String::from("private"),
        },
    };
    let reply = exception(&failure);
    assert_eq!(reply.code, "500");
    assert!(reply.error_type.is_empty());
    assert_eq!(reply.param, None);
    assert!(reply.message.contains(SCW));
    assert!(!reply.message.contains("private"));
}

#[tokio::test]
async fn live_audio_without_runtime() {
    let mut call = deployment("", &[(OVH, "stale")], KEYLESS);
    call.regional = None;
    transcribed(Tag::OVHCloud, &call, "Bearer None").await;
}
