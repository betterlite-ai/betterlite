#![cfg(test)]

use betterlite_models::identity::provider_id::ProviderId;

use super::{VideoConfigTag, get_provider_video_config};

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
