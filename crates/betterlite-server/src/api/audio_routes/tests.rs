#![cfg(test)]

mod aliases;
mod deviations;
mod errors;
mod formats;
mod media;
mod models;
mod support;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::decode_speech_request;

#[tokio::test]
async fn audio_route_aliases() {
    aliases::run().await;
}

#[tokio::test]
async fn audio_user_model_and_form() {
    models::run().await;
}

#[tokio::test]
async fn speech_media_and_chunks() {
    media::run().await;
}

#[tokio::test]
async fn transcription_response_formats() {
    formats::run().await;
}

#[tokio::test]
async fn audio_error_shapes() {
    errors::run().await;
}

#[tokio::test]
async fn compatibility_deviations() {
    deviations::run().await;
}

#[test]
fn replays_corpus() {
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/audio_routes");
    let mut count = 0_usize;
    for entry in std::fs::read_dir(&corpus).expect("the audio corpus directory") {
        let path = entry.expect("a corpus entry").path();
        let bytes = std::fs::read(&path).expect("a corpus seed reads");
        let _outcome = decode_speech_request(&bytes, &ApiLimits::default());
        count = count.saturating_add(1);
    }
    assert!(count > 0, "the audio corpus has seeds");
}
