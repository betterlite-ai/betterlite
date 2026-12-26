#![cfg(test)]

use super::Generation;
use betterlite_core::api::fal::images::settings::FalImageSettings;
use betterlite_core::api::media_providers::{Mapping, Profile};
use betterlite_models::catalog::ModelCatalog;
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
    let given: ImageParams =
        serde_json::from_str(r#"{"quality":"hd","size":"1536x1024"}"#).unwrap();
    let options = config
        .profile
        .map_openai_params(
            &given,
            ImageParams::new(),
            Mapping {
                model,
                drop_params: false,
                catalog: &ModelCatalog::default(),
            },
        )
        .unwrap();
    let expected: ImageParams =
        serde_json::from_str(r#"{"quality":"high","image_size":{"width":1536,"height":1024}}"#)
            .unwrap();
    assert_eq!(options, expected);
    assert_eq!(
        config.map_openai_params(&given, options, model, false),
        expected
    );
}
