#![cfg(test)]

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{
    ImageHeaders, ImageHttpResponse, ImageParams,
};
use rstest::rstest;
use serde_json::Number;

use super::error::FalConfigError;
use super::reply::FalImageAnswer;
use super::{FalImageConfig, FalMapping, fal_image_config};
use crate::api::fal::bytedance::BytedanceModel;
use crate::api::fal::flux::FluxProfile;
use crate::api::fal::images::error::FalImageError;
use crate::api::fal::images::settings::FalImageSettings;

fn reply(body: &str) -> ImageHttpResponse {
    ImageHttpResponse {
        status_code: 200,
        headers: ImageHeaders::new(),
        body: body.as_bytes().to_vec(),
    }
}

fn params(entries: &[(&str, Json)]) -> ImageParams {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

#[rstest]
#[case::gpt_image_before_recraft("openai/gpt-image-2/recraft-style", FalImageConfig::GptImage2)]
#[case::nano_banana("fal-ai/nano-banana", FalImageConfig::NanoBanana)]
#[case::gemini_flash_image("fal-ai/gemini-25-flash-image", FalImageConfig::NanoBanana)]
#[case::imagen4("fal-ai/imagen4/preview", FalImageConfig::Imagen4)]
#[case::imagen_dash_upper("fal-ai/Imagen-4/fast", FalImageConfig::Imagen4)]
#[case::recraft("fal-ai/recraft/v3/text-to-image", FalImageConfig::RecraftV3)]
#[case::recraft_before_flux_pro("fal-ai/recraft/flux-pro", FalImageConfig::RecraftV3)]
#[case::bria("bria/text-to-image/3.2", FalImageConfig::Bria)]
#[case::bria_before_flux_ultra("fal-ai/bria/flux-pro-ultra", FalImageConfig::Bria)]
#[case::flux_pro_ultra("fal-ai/flux-pro/v1.1-ultra", FalImageConfig::Flux(FluxProfile::Ultra))]
#[case::flux_pro_upper_ultra("fal-ai/FLUX-PRO/ULTRA", FalImageConfig::Flux(FluxProfile::Ultra))]
#[case::flux_pro("fal-ai/flux-pro/v1.1", FalImageConfig::Flux(FluxProfile::ProV11))]
#[case::flux_dev("fal-ai/flux/dev", FalImageConfig::Flux(FluxProfile::Dev))]
#[case::flux_dash_dev("fal-ai/flux-dev-lora", FalImageConfig::Flux(FluxProfile::Dev))]
#[case::flux_dev_ultra_is_dev("fal-ai/flux/dev/ultra", FalImageConfig::Flux(FluxProfile::Dev))]
#[case::flux_schnell("fal-ai/flux/schnell", FalImageConfig::Flux(FluxProfile::Schnell))]
#[case::bare_schnell("my-schnell-model", FalImageConfig::Flux(FluxProfile::Schnell))]
#[case::seedream(
    "fal-ai/bytedance/seedream/v3/text-to-image",
    FalImageConfig::Bytedance(BytedanceModel::SeedreamV3)
)]
#[case::dreamina(
    "fal-ai/bytedance/dreamina/v3.1/text-to-image",
    FalImageConfig::Bytedance(BytedanceModel::DreaminaV31)
)]
#[case::ideogram("fal-ai/ideogram/v3", FalImageConfig::IdeogramV3)]
#[case::ideogram_before_stable_diffusion(
    "fal-ai/ideogram/stable-diffusion",
    FalImageConfig::IdeogramV3
)]
#[case::stable_diffusion("fal-ai/stable-diffusion-v35-medium", FalImageConfig::StableDiffusion)]
#[case::ultra_alone_is_generic("fal-ai/ultra-model", FalImageConfig::Generic)]
#[case::generic("fal-ai/some-model", FalImageConfig::Generic)]
fn media_providers_fal_selector_tests_markers_in_source_order(
    #[case] model: &str,
    #[case] expected: FalImageConfig,
) {
    assert_eq!(fal_image_config(model), expected);
}

#[rstest]
#[case::generic_posts_to_the_base(
    FalImageConfig::Generic,
    "fal-ai/some-model",
    None,
    "https://fal.run"
)]
#[case::ultra_endpoint(
    FalImageConfig::Flux(FluxProfile::Ultra),
    "fal-ai/flux-pro/ultra",
    None,
    "https://fal.run/fal-ai/flux-pro/v1.1-ultra"
)]
#[case::nano_banana_adds_the_prefix(
    FalImageConfig::NanoBanana,
    "nano-banana-2",
    None,
    "https://fal.run/fal-ai/nano-banana-2"
)]
#[case::gpt_image_adds_openai(
    FalImageConfig::GptImage2,
    "gpt-image-2",
    None,
    "https://fal.run/openai/gpt-image-2"
)]
#[case::stable_diffusion_keeps_a_path(
    FalImageConfig::StableDiffusion,
    "custom/stable-diffusion-x",
    None,
    "https://fal.run/custom/stable-diffusion-x"
)]
#[case::dreamina_endpoint(
    FalImageConfig::Bytedance(BytedanceModel::DreaminaV31),
    "fal-ai/bytedance/dreamina",
    Some("http://upstream.test/"),
    "http://upstream.test/fal-ai/bytedance/dreamina/v3.1/text-to-image"
)]
#[case::recraft_endpoint(
    FalImageConfig::RecraftV3,
    "fal-ai/recraft",
    Some(""),
    "https://fal.run/fal-ai/recraft/v3/text-to-image"
)]
fn media_providers_fal_complete_url_follows_the_profile(
    #[case] config: FalImageConfig,
    #[case] model: &str,
    #[case] api_base: Option<&str>,
    #[case] expected: &str,
) {
    let settings = FalImageSettings::default();
    assert_eq!(config.complete_url(&settings, api_base, model), expected);
}

#[test]
fn media_providers_fal_gpt_image_alone_supports_quality() {
    assert!(
        FalImageConfig::GptImage2
            .supported_openai_params()
            .contains(&"quality")
    );
    assert!(
        !FalImageConfig::Generic
            .supported_openai_params()
            .contains(&"quality")
    );
    assert_eq!(
        FalImageConfig::Flux(FluxProfile::Dev).supported_openai_params(),
        ["n", "response_format", "size"]
    );
}

#[rstest]
#[case::ultra_maps_an_aspect_ratio(
    FalImageConfig::Flux(FluxProfile::Ultra),
    "aspect_ratio",
    r#""16:9""#
)]
#[case::schnell_maps_an_image_size(
    FalImageConfig::Flux(FluxProfile::Schnell),
    "image_size",
    r#""landscape_16_9""#
)]
#[case::dreamina_maps_like_schnell(
    FalImageConfig::Bytedance(BytedanceModel::DreaminaV31),
    "image_size",
    r#""landscape_16_9""#
)]
#[case::generic_keeps_the_size(FalImageConfig::Generic, "size", r#""1792x1024""#)]
#[case::gpt_image_splits_the_size(
    FalImageConfig::GptImage2,
    "image_size",
    r#"{"width":1792,"height":1024}"#
)]
fn media_providers_fal_map_runs_the_profile_mapping(
    #[case] config: FalImageConfig,
    #[case] field: &str,
    #[case] expected: &str,
) {
    let catalog = ModelCatalog::default();
    let given = params(&[("size", Json::Text("1792x1024".to_owned()))]);
    let call = FalMapping {
        model: "fal-ai/model",
        drop_params: false,
        catalog: &catalog,
    };
    let mapped = config
        .map_openai_params(&given, ImageParams::new(), call)
        .unwrap();
    let wanted: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(mapped[field], wanted);
}

#[test]
fn media_providers_fal_map_refuses_an_unknown_param_without_drop_params() {
    let catalog = ModelCatalog::default();
    let given = params(&[("style", Json::Text("vivid".to_owned()))]);
    let call = FalMapping {
        model: "fal-ai/ideogram/v3",
        drop_params: false,
        catalog: &catalog,
    };
    let failure = FalImageConfig::IdeogramV3
        .map_openai_params(&given, ImageParams::new(), call)
        .unwrap_err();
    assert!(matches!(failure, FalConfigError::Ideogram(_)), "{failure}");
    let dropped = FalImageConfig::IdeogramV3
        .map_openai_params(
            &given,
            ImageParams::new(),
            FalMapping {
                drop_params: true,
                ..call
            },
        )
        .unwrap();
    assert!(dropped.is_empty());
}

#[test]
fn media_providers_fal_generic_reply_keeps_the_provider_fields() {
    let answer = FalImageConfig::Generic
        .transform_response(
            &reply(r#"{"images":[{"url":"https://fal.test/1.png","width":512,"height":256,"content_type":"image/png"}]}"#),
            7,
        )
        .unwrap();
    let FalImageAnswer::Fields(answered) = answer else {
        panic!("the generic profile keeps the provider fields");
    };
    assert_eq!(answered.created, 7);
    let image = &answered.data[0];
    assert_eq!(image.url.as_deref(), Some("https://fal.test/1.png"));
    let fields = image.provider_specific_fields.as_ref().unwrap();
    assert_eq!(fields["width"], Json::Number(Number::from(512_u16)));
    assert_eq!(fields["height"], Json::Number(Number::from(256_u16)));
    assert_eq!(fields["content_type"], Json::Text("image/png".to_owned()));
}

#[rstest]
#[case::gpt_image(FalImageConfig::GptImage2)]
#[case::nano_banana(FalImageConfig::NanoBanana)]
#[case::flux_dev(FalImageConfig::Flux(FluxProfile::Dev))]
#[case::seedream(FalImageConfig::Bytedance(BytedanceModel::SeedreamV3))]
fn media_providers_fal_reply_of_a_fal_image_profile_keeps_the_fields(
    #[case] config: FalImageConfig,
) {
    let body = r#"{"images":[{"url":"u","width":4}],"seed":1,"timings":{"inference":1}}"#;
    let answer = config.transform_response(&reply(body), 1).unwrap();
    let FalImageAnswer::Fields(answered) = answer else {
        panic!("the profile keeps the provider fields");
    };
    assert_eq!(answered.data[0].url.as_deref(), Some("u"));
    let fields = answered.data[0].provider_specific_fields.as_ref().unwrap();
    assert_eq!(fields["width"], Json::Number(Number::from(4_u8)));
}

#[rstest]
#[case::imagen(
    FalImageConfig::Imagen4,
    r#"{"images":[{"url":"u","width":4}],"seed":1}"#
)]
#[case::recraft(FalImageConfig::RecraftV3, r#"{"images":[{"url":"u","width":4}]}"#)]
#[case::bria_reads_the_singular_image(FalImageConfig::Bria, r#"{"image":{"url":"u","width":4}}"#)]
#[case::ideogram(FalImageConfig::IdeogramV3, r#"{"images":[{"url":"u","width":4}]}"#)]
#[case::stable_diffusion(
    FalImageConfig::StableDiffusion,
    r#"{"images":[{"url":"u","width":4}]}"#
)]
fn media_providers_fal_reply_of_a_url_profile_fills_the_response(
    #[case] config: FalImageConfig,
    #[case] body: &str,
) {
    let answer = config.transform_response(&reply(body), 9).unwrap();
    let FalImageAnswer::Plain(filled) = answer else {
        panic!("the profile keeps only the url");
    };
    assert_eq!(filled.created, 9);
    let data = filled.data.unwrap();
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].url.as_deref(), Some("u"));
}

#[rstest]
#[case::plain_profile(FalImageConfig::Imagen4)]
#[case::fields_profile(FalImageConfig::GptImage2)]
fn media_providers_fal_reply_that_is_not_json_keeps_the_upstream_status(
    #[case] config: FalImageConfig,
) {
    let failure = config
        .transform_response(&reply("not json"), 1)
        .unwrap_err();
    assert!(
        matches!(
            failure,
            FalConfigError::Fal(FalImageError::ReplyDecode { status: 200, .. })
        ),
        "{failure}"
    );
}
