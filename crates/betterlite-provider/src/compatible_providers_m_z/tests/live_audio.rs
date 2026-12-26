#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::time::Duration;

use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag as Tag;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use rstest::rstest;

use super::audio::{Recorder, clip, input};
use super::deployment;
use crate::compatible_providers::tests::live_credentials::{config, entry};
use crate::compatible_providers_m_z::audio::{AudioError, exception, transcribe};
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};

const OVH: &str = "OVHCLOUD_API_KEY";
const SCW: &str = "SCW_SECRET_KEY";

async fn upload(tag: Tag, call: &Deployment, authorization: &'static str) {
    let transport = Recorder {
        status: 200,
        authorization,
    };
    transcribe(tag, call, &input(&clip()), &transport)
        .await
        .unwrap();
}

#[tokio::test]
async fn live_audio_ovh_rotation() {
    let reader = manager(&[(OVH, "first")]);
    let environment = BTreeMap::from([(OVH.to_owned(), String::from("stale"))]);
    let runtime = live_runtime(
        &config(""),
        &reader,
        Some(vec![OVH.to_owned()]),
        environment,
    );
    let mut call = entry("whisper", None, &runtime);
    call.api_base = String::from("https://audio.test/v1");
    call.timeout = Duration::from_secs(8);
    upload(Tag::OVHCloud, &call, "Bearer first").await;
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(OVH.to_owned(), String::from("second"));
    upload(Tag::OVHCloud, &call, "Bearer second").await;
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    upload(Tag::OVHCloud, &call, "Bearer None").await;
    assert_eq!(asked(&reader), [OVH, OVH, OVH]);
}

#[rstest]
#[case::key("passed", "Bearer passed")]
#[case::empty("", "Bearer ")]
#[tokio::test]
async fn live_audio_ovh_passed(#[case] key: &str, #[case] expected: &'static str) {
    let reader = manager(&[(OVH, "unused")]);
    let runtime = live_runtime(
        &config(""),
        &reader,
        Some(vec![OVH.to_owned()]),
        BTreeMap::new(),
    );
    let mut call = entry("whisper", Some(key), &runtime);
    call.api_base = String::from("https://audio.test/v1");
    call.timeout = Duration::from_secs(8);
    upload(Tag::OVHCloud, &call, expected).await;
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_audio_scaleway_map() {
    let reader = manager(&[(SCW, "unused")]);
    let environment = BTreeMap::from([(SCW.to_owned(), String::from("first"))]);
    let runtime = live_runtime(
        &config(""),
        &reader,
        Some(vec![OVH.to_owned()]),
        environment,
    );
    let mut call = entry("whisper", None, &runtime);
    call.api_base = String::from("https://audio.test/v1");
    call.timeout = Duration::from_secs(8);
    upload(Tag::Scaleway, &call, "Bearer first").await;
    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(SCW.to_owned(), String::from("second"));
    upload(Tag::Scaleway, &call, "Bearer second").await;
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_audio_scaleway_empty() {
    let reader = manager(&[(SCW, "unused")]);
    let runtime = live_runtime(&config(""), &reader, None, BTreeMap::new());
    let call = entry("whisper", Some(""), &runtime);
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
    let mut call = deployment(
        "",
        &[(OVH, "stale")],
        r#"{"model":"whisper","api_base":"https://audio.test/v1","timeout":8}"#,
    );
    call.regional = None;
    upload(Tag::OVHCloud, &call, "Bearer None").await;
}
