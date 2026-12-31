use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Bench, Outcome, handled, lookups, params, request, text};
use crate::api::video_generation_call::error::VideoGenerationCallError;
use crate::api::video_generation_call::options::requested_optional_params;
use crate::api::video_generation_call::providers::openai_video_params;

#[test]
fn generation_selects_the_eden_config_for_a_seller_model() {
    let mut bench = Bench::new(Outcome::Answers);
    let mut call = request();
    call.custom_llm_provider = Some("edenai".to_owned());
    call.model = Some("pruna/p-video".to_owned());
    bench.run(call).expect("the installed config answers");
    assert_eq!(lookups(&bench.journal), ["EdenAIVideoConfig"]);
    let seen = handled(&bench.journal);
    assert_eq!(seen.model, "pruna/p-video");
    assert_eq!(seen.custom_llm_provider, "edenai");
}

#[rstest]
#[case::seller(Some("edenai"), "pruna/p-video", "file_id", "file_lake")]
#[case::qualified(None, "edenai/pruna/p-video", "image_url", "https://mock/lake.png")]
#[case::inferred(Some(""), "edenai/pruna/p-video", "file_id", "file_snow")]
fn eden_reference_reaches_the_provider_as_json(
    #[case] provider: Option<&str>,
    #[case] model: &str,
    #[case] field: &str,
    #[case] value: &str,
) {
    let mut call = request();
    call.custom_llm_provider = provider.map(str::to_owned);
    call.model = Some(model.to_owned());
    let reference = Json::Object(params(&[(field, text(value))]));
    call.kwargs = params(&[("input_reference", reference.clone())]);
    let options = requested_optional_params(&mut call).unwrap();
    assert!(options.video.input_reference.is_none());
    let mapped = openai_video_params(&options.video);
    assert_eq!(mapped.get("input_reference"), Some(&reference));
}

#[rstest]
#[case::openai(None, "openai/sora-2")]
#[case::explicit(Some("openai"), "edenai/pruna/p-video")]
fn non_eden_references_still_require_media(#[case] provider: Option<&str>, #[case] model: &str) {
    let mut call = request();
    call.custom_llm_provider = provider.map(str::to_owned);
    call.model = Some(model.to_owned());
    let reference = Json::Object(params(&[("file_id", text("file_lake"))]));
    call.kwargs = params(&[("input_reference", reference)]);
    let error = requested_optional_params(&mut call).unwrap_err();
    assert!(matches!(
        error,
        VideoGenerationCallError::FieldType {
            field: "input_reference",
            expected: "a file reference",
        }
    ));
}
