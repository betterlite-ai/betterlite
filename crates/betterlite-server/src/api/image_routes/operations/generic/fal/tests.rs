#![cfg(test)]

use super::Generation;
use betterlite_core::api::fal::images::settings::FalImageSettings;
use betterlite_core::api::media_providers::Profile;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams};
use betterlite_provider::api::image_contracts::generation::BaseImageGenerationConfig as _;
use std::sync::Mutex;

#[test]
fn mapped_image_options() {
    let config = Generation {
        settings: FalImageSettings::default(),
        auth: ImageHeaders::new(),
        profile: Profile::Gpt,
        kept: &Mutex::new(None),
    };
    let model = "gpt-image-2";
    assert!(
        config
            .get_supported_openai_params(model)
            .contains(&"quality".to_owned())
    );
    let options = ImageParams::from([("quality".to_owned(), Json::Text("high".to_owned()))]);
    assert_eq!(
        config.map_openai_params(&ImageParams::new(), options.clone(), model, false),
        options
    );
}
