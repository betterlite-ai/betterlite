#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use rstest::rstest;

use super::{VideoConfigTag, get_provider_video_config};
use crate::api::video_generation_call::VideoGenerationRequest;
use crate::api::video_generation_call::options::requested_optional_params;
use crate::api::video_generation_call::providers::openai_video_params;

#[test]
fn edenai_selects_its_video_config() {
    assert_eq!(
        get_provider_video_config(None, ProviderId::Edenai).unwrap(),
        Some(VideoConfigTag::EdenAi)
    );
    assert_eq!(
        get_provider_video_config(Some("sora-2"), ProviderId::Edenai).unwrap(),
        Some(VideoConfigTag::EdenAi)
    );
    assert_eq!(VideoConfigTag::EdenAi.class_name(), "EdenAIVideoConfig");
}

#[rstest]
#[case::explicit(Some("edenai"), "pruna/p-video", r#"{"file_id":"file_lake"}"#)]
#[case::prefix(
    None,
    "edenai/pruna/p-video",
    r#"{"image_url":"https://example.test/frame"}"#
)]
fn eden_reference_reaches_the_provider_as_json(
    #[case] provider: Option<&str>,
    #[case] model: &str,
    #[case] raw: &str,
) {
    let mut call = VideoGenerationRequest::new("lake".to_owned());
    call.custom_llm_provider = provider.map(str::to_owned);
    call.model = Some(model.to_owned());
    let reference: Json = serde_json::from_str(raw).unwrap();
    call.kwargs
        .insert("input_reference".to_owned(), reference.clone());
    let options = requested_optional_params(&mut call).unwrap();
    assert_eq!(options.video.input_reference, None);
    assert_eq!(
        openai_video_params(&options.video).get("input_reference"),
        Some(&reference)
    );
}

#[test]
fn eden_prefix_with_openai_provider_still_requires_a_file_reference() {
    let mut call = VideoGenerationRequest::new("lake".to_owned());
    call.custom_llm_provider = Some("openai".to_owned());
    call.model = Some("edenai/pruna/p-video".to_owned());
    call.kwargs.insert(
        "input_reference".to_owned(),
        serde_json::from_str(r#"{"file_id":"file_lake"}"#).unwrap(),
    );
    assert!(requested_optional_params(&mut call).is_err());
}
