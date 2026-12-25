#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag as Tag;

use super::audio::{Recorder, clip, input};
use crate::compatible_providers::tests::live_credentials::config;
use crate::compatible_providers_m_z::audio::transcribe;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};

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

fn hosted_ovhcloud() -> Option<Vec<String>> {
    Some(vec![String::from("OVHCLOUD_API_KEY")])
}

#[tokio::test]
async fn live_audio_ovhcloud_sends_the_manager_key_and_a_rotated_one_reaches_the_next_call() {
    let reader = manager(&[("OVHCLOUD_API_KEY", "vault-one")]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        hosted_ovhcloud(),
        BTreeMap::new(),
    );
    let entry = audio_entry(KEYLESS, &runtime);

    transcribed(Tag::OVHCloud, &entry, "Bearer vault-one").await;
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("OVHCLOUD_API_KEY"), String::from("vault-two"));
    transcribed(Tag::OVHCloud, &entry, "Bearer vault-two").await;

    assert_eq!(asked(&reader), ["OVHCLOUD_API_KEY", "OVHCLOUD_API_KEY"]);
}

#[tokio::test]
async fn live_audio_a_deployment_key_leaves_the_ovhcloud_variable_unasked() {
    let reader = manager(&[("OVHCLOUD_API_KEY", "vault-one")]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        hosted_ovhcloud(),
        BTreeMap::new(),
    );

    transcribed(
        Tag::OVHCloud,
        &audio_entry(KEYED, &runtime),
        "Bearer sk-deployment",
    )
    .await;

    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_audio_scaleway_reads_the_live_map_on_every_call() {
    let reader = manager(&[("SCW_SECRET_KEY", "vault-scaleway")]);
    let environment = BTreeMap::from([(String::from("SCW_SECRET_KEY"), String::from("map-one"))]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        hosted_ovhcloud(),
        environment,
    );
    let entry = audio_entry(KEYLESS, &runtime);

    transcribed(Tag::Scaleway, &entry, "Bearer map-one").await;
    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(String::from("SCW_SECRET_KEY"), String::from("map-two"));
    transcribed(Tag::Scaleway, &entry, "Bearer map-two").await;

    assert!(asked(&reader).is_empty());
}
