#![cfg(test)]

use rstest::rstest;

use super::Profile;
use crate::api::fal::images::settings::FalImageSettings;

#[rstest]
#[case::gpt(
    "GPT-image-2-recraft-nano-banana",
    "openai/GPT-image-2-recraft-nano-banana"
)]
#[case::nano("nano-banana-imagen4", "fal-ai/nano-banana-imagen4")]
#[case::flash("gemini-25-flash-image", "fal-ai/gemini-25-flash-image")]
#[case::imagen("imagen4-recraft", "fal-ai/imagen4/preview")]
#[case::imagen_alias("imagen-4", "fal-ai/imagen4/preview")]
#[case::recraft("recraft-bria", "fal-ai/recraft/v3/text-to-image")]
#[case::bria("flux-pro-BRIA", "bria/text-to-image/3.2")]
#[case::ultra("ULTRA-flux-pro-flux/dev", "fal-ai/flux-pro/v1.1-ultra")]
#[case::pro("flux-pro-flux/dev", "fal-ai/flux-pro/v1.1")]
#[case::dev("schnell-flux/dev", "fal-ai/flux/dev")]
#[case::dev_alias("flux-dev", "fal-ai/flux/dev")]
#[case::fast("bytedance/seedream-SCHNELL", "fal-ai/flux/schnell")]
#[case::seed(
    "bytedance/dreamina-bytedance/seedream",
    "fal-ai/bytedance/seedream/v3/text-to-image"
)]
#[case::dream(
    "bytedance/dreamina-ideogram",
    "fal-ai/bytedance/dreamina/v3.1/text-to-image"
)]
#[case::ideogram("stable-diffusion-ideogram", "fal-ai/ideogram/v3")]
#[case::stable("stable-diffusion", "fal-ai/stable-diffusion")]
#[case::generic("other", "")]
fn profile_precedence(#[case] model: &str, #[case] endpoint: &str) {
    let profile = Profile::select(model);
    let settings = FalImageSettings::default();
    assert_eq!(
        profile.url(&settings, Some("https://mock/"), model),
        settings.complete_url(Some("https://mock"), endpoint)
    );
    assert_eq!(
        profile.supported().contains(&"quality"),
        endpoint.starts_with("openai/")
    );
}
