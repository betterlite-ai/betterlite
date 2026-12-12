#![cfg(test)]

use rstest::rstest;

use super::SpeechProviders;
use crate::provider::Adapter as _;

#[rstest]
#[case::elevenlabs("elevenlabs", Some(SpeechProviders))]
#[case::deepgram("deepgram", Some(SpeechProviders))]
#[case::aws_polly("aws_polly", Some(SpeechProviders))]
#[case::nvidia_riva("nvidia_riva", Some(SpeechProviders))]
#[case::soniox("soniox", Some(SpeechProviders))]
#[case::unrecognized("unrecognized", None)]
fn speech_providers_register_family_slugs(
    #[case] slug: &str,
    #[case] expected: Option<SpeechProviders>,
) {
    assert_eq!(SpeechProviders::from_slug(slug), expected);
}
