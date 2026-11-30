#![cfg(test)]

use super::*;

#[test]
fn request_embedder_takes_the_session_drop_params() {
    let wire = EmbeddingSettingsWire {
        drop_params: Some(true),
        ..EmbeddingSettingsWire::default()
    };
    let embedder = WheelEmbedder::build(&wire).unwrap();
    assert!(embedder.defaults.global_drop_params);
}

#[test]
fn request_embedder_defaults_drop_params_to_false() {
    let embedder = WheelEmbedder::build(&EmbeddingSettingsWire::default()).unwrap();
    assert!(!embedder.defaults.global_drop_params);
}
