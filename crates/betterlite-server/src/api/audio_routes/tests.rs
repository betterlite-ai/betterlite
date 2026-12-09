#![cfg(test)]

mod aliases;
mod deviations;
mod errors;
mod formats;
mod media;
mod models;
mod support;

use std::fs;
use std::path::PathBuf;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::decode_speech_request;
use rstest::rstest;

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

// this corpus replay runs under the gate's replays_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_corpus(#[files("fuzz/corpus/audio_routes/*")] path: PathBuf) {
    let bytes = fs::read(&path).expect("a corpus seed reads");
    let _outcome = decode_speech_request(&bytes, &ApiLimits::default());
}
