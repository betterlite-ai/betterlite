use betterlite_models::catalog::{ModelCatalog, UnknownFields};

use super::support::{MapVision, World};
use crate::complexity_placement_gates::vision::{
    CatalogVision, Verdict, VisionLookup as _, model_declares_vision_support,
};

fn declaration_world() -> World {
    let mut world = World::new();
    world
        .deployment("declared", Some(true))
        .deployment_on("mixed", "declared", Some(true))
        .deployment_on("mixed", "other", Some(false))
        .deployment_on("fallback", "mapped", None)
        .deployment_on("fallback-empty", "", None);
    world
}

pub(super) fn declares_vision_support() {
    let world = declaration_world();
    let vision = MapVision::new(&[
        ("mapped", Verdict::Supported),
        ("off", Verdict::Disabled),
        ("fallback-empty", Verdict::Supported),
    ]);
    let expected = [
        ("declared", true),
        ("mixed", false),
        ("mapped", true),
        ("off", false),
        ("unmapped", false),
        ("fallback", true),
        ("fallback-empty", true),
    ];
    for (model, supported) in expected {
        assert_eq!(
            model_declares_vision_support(&vision, &world.deployments, model),
            supported,
            "{model}"
        );
    }
    assert_eq!(Verdict::from(Some(true)), Verdict::Supported);
    assert_eq!(Verdict::from(Some(false)), Verdict::Disabled);
    assert_eq!(Verdict::from(None), Verdict::Unknown);
}

#[test]
fn catalog_vision_reads_the_model_map() {
    let catalog = ModelCatalog::parse(
        r#"{"map-vision":{"supports_vision":true,"litellm_provider":"openai"},"map-text":{"supports_vision":false,"litellm_provider":"openai"},"map-quiet":{"litellm_provider":"openai"}}"#.as_bytes(),
        UnknownFields::Warn,
    )
    .unwrap();
    let vision = CatalogVision { catalog: &catalog };
    assert_eq!(vision.verdict("map-vision"), Verdict::Supported);
    assert_eq!(vision.verdict("map-text"), Verdict::Disabled);
    assert_eq!(vision.verdict("map-quiet"), Verdict::Unknown);
    assert_eq!(vision.verdict("map-missing"), Verdict::Unknown);
}
