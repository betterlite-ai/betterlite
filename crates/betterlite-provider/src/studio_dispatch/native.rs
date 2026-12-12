#![expect(
    clippy::pub_use,
    reason = "B035 exposes the Studio native capability leaves that the later API tasks consume"
)]

pub mod agents;
pub mod content;
pub mod guardrails;
pub mod image;
pub mod interactions;
pub mod metadata;
pub mod transcription;
pub mod unbuilt;
pub mod video;
// The Studio capabilities other tasks consume later; no HTTP path is mounted here.
