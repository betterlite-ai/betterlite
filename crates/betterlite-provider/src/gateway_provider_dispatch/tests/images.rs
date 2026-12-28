use betterlite_context::media_config_selection::image_edit::ImageEditConfigTag;
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_openai::openrouter_image::edit::get_openrouter_image_edit_config;
use betterlite_openai::openrouter_image::generation::get_openrouter_image_generation_config;
use rstest::rstest;

use crate::gateway_provider_dispatch::images::{ImageConfig, ImageTag, openrouter_config};

const MODEL: &str = "google/gemini-2.5-flash-image-preview";

#[test]
fn the_openrouter_generation_tag_gets_the_openrouter_config() {
    let tag = ImageGenerationConfigTag::OpenRouter(String::from(MODEL));
    assert_eq!(
        openrouter_config(&ImageTag::Generation(&tag)),
        Some(ImageConfig::Generation(
            get_openrouter_image_generation_config(MODEL)
        ))
    );
}

#[test]
fn the_openrouter_edit_tag_gets_the_openrouter_config() {
    let tag = ImageEditConfigTag::OpenRouter(String::from(MODEL));
    assert_eq!(
        openrouter_config(&ImageTag::Edit(&tag)),
        Some(ImageConfig::Edit(get_openrouter_image_edit_config(MODEL)))
    );
}

#[rstest]
#[case::openai(ImageGenerationConfigTag::OpenAi(String::from(MODEL)))]
#[case::azure(ImageGenerationConfigTag::Azure(String::from(MODEL)))]
#[case::gemini(ImageGenerationConfigTag::Gemini(String::from(MODEL)))]
#[case::proxy(ImageGenerationConfigTag::LiteLlmProxy)]
#[case::eden(ImageGenerationConfigTag::EdenAi)]
fn other_generation_tags_get_no_config(#[case] tag: ImageGenerationConfigTag) {
    assert_eq!(openrouter_config(&ImageTag::Generation(&tag)), None);
}

#[rstest]
#[case::openai(ImageEditConfigTag::OpenAi(String::from(MODEL)))]
#[case::hosted_vllm(ImageEditConfigTag::HostedVllm(String::from(MODEL)))]
#[case::azure(ImageEditConfigTag::Azure)]
#[case::bedrock(ImageEditConfigTag::Bedrock(String::from(MODEL)))]
fn other_edit_tags_get_no_config(#[case] tag: ImageEditConfigTag) {
    assert_eq!(openrouter_config(&ImageTag::Edit(&tag)), None);
}

#[test]
fn eden_generation_only_selects_eden_and_maps_the_supported_fields() {
    use crate::gateway_provider_dispatch::media::image_request;
    use betterlite_openai::edenai_common::EdenAiEnv;
    use betterlite_openai::edenai_image::PlanInput;
    use betterlite_openai::openai_base_config::{Headers, Object};
    use secrecy::SecretString;

    let key = SecretString::from("eden-key");
    let input = PlanInput {
        model: "openai/gpt-image-1-mini",
        api_base: Some("https://mock/v3"),
        api_key: Some(&key),
        headers: &Headers::new(),
        env: &EdenAiEnv::default(),
    };
    let given = serde_json::from_str(r#"{"n":1,"noise":true}"#).unwrap();
    let options = Object::new();
    let request = image_request(
        &ImageGenerationConfigTag::EdenAi,
        &input,
        "lake",
        &given,
        &options,
    )
    .unwrap()
    .unwrap();
    assert_eq!(request.plan.url, "https://mock/v3/images/generations");
    assert_eq!(request.body.get("model").unwrap(), input.model);
    assert_eq!(request.body.get("prompt").unwrap(), "lake");
    assert_eq!(request.body.get("n").unwrap(), 1_i32);
    assert!(!request.body.contains_key("noise"));
    assert!(
        image_request(
            &ImageGenerationConfigTag::LiteLlmProxy,
            &input,
            "lake",
            &given,
            &options
        )
        .is_none()
    );
}
