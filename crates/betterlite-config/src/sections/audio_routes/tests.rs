#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::{AUDIO_SPEECH_CHUNK_SIZE_ENV, DEFAULT_AUDIO_SPEECH_CHUNK_SIZE, Raw, Settings};
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::Section as _;

fn settings(pairs: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let environment: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Raw::default().convert(&environment)
}

#[test]
fn loads_settings() {
    let unset = settings(&[]).expect("an unset setting takes the default");
    assert_eq!(
        unset.audio_speech_chunk_size,
        DEFAULT_AUDIO_SPEECH_CHUNK_SIZE
    );
    assert_eq!(DEFAULT_AUDIO_SPEECH_CHUNK_SIZE, 8192);
    let overridden =
        settings(&[(AUDIO_SPEECH_CHUNK_SIZE_ENV, "3")]).expect("a positive size loads");
    assert_eq!(overridden.audio_speech_chunk_size, 3);
    let empty = settings(&[(AUDIO_SPEECH_CHUNK_SIZE_ENV, "")]).expect("an empty value is unset");
    assert_eq!(
        empty.audio_speech_chunk_size,
        DEFAULT_AUDIO_SPEECH_CHUNK_SIZE
    );
}

#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
#[case::text("three")]
fn rejects_nonpositive_and_unreadable_sizes(#[case] value: &str) {
    let error = settings(&[(AUDIO_SPEECH_CHUNK_SIZE_ENV, value)]).expect_err("the size is refused");
    let text = error.to_string();
    assert!(
        text.contains(AUDIO_SPEECH_CHUNK_SIZE_ENV),
        "the error names the setting: {text}"
    );
    match value {
        "0" => assert!(matches!(error, ConfigError::InvalidScalar { .. })),
        _ => assert!(matches!(error, ConfigError::Environment { .. })),
    }
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/audio-routes-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([(AUDIO_SPEECH_CHUNK_SIZE_ENV.to_owned(), "3".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(config.sections.audio_routes.audio_speech_chunk_size, 3);
}
