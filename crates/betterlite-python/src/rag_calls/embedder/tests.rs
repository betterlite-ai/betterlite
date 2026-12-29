#![cfg(test)]

use super::{EmbedError, EmbeddingRecord, EmbeddingSettingsWire, WheelEmbedder, floats};

#[test]
fn embedder_rejects_a_similarity_score() {
    let record: EmbeddingRecord =
        serde_json::from_str(r#"{"object":"embedding","index":0,"embedding":0.5}"#).unwrap();
    let EmbedError::Failed { model, message } = floats(&record, "similarity").unwrap_err();
    assert_eq!(model, "similarity");
    assert_eq!(message, "the provider answered a scalar embedding");
}

#[test]
fn request_embedder_takes_the_session_drop_params() {
    let wire = EmbeddingSettingsWire {
        api_base: None,
        api_key: None,
        openai_key: None,
        drop_params: Some(true),
    };
    let embedder = WheelEmbedder::build(&wire).unwrap();
    assert!(embedder.defaults.global_drop_params);
}

#[test]
fn request_embedder_defaults_drop_params_to_false() {
    let embedder = WheelEmbedder::build(&EmbeddingSettingsWire::default()).unwrap();
    assert!(!embedder.defaults.global_drop_params);
}
