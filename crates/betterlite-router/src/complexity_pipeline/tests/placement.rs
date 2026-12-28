use super::routing::{messages, setup};
use super::{Json, JsonMap, rstest};
use crate::classifier_context::images::VisionSettings;
use crate::complexity_pipeline::PipelineError;
use crate::complexity_pipeline::fixtures::scenario::Mode;
use crate::complexity_pipeline::session::Draw;
use crate::complexity_placement_gates::error::GateError;
use crate::tier_definitions::checks::ClassifierKind;
use betterlite_prompts::message_content::Message;
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use std::sync::Mutex;

fn picture() -> Vec<Message> {
    let raw = r#"[{"role":"user","content":[{"type":"text","text":"hello"},{"type":"image_url","image_url":{"url":"https://example.org/i"}}]}]"#;
    serde_json::from_str(raw).unwrap()
}

fn session() -> JsonMap {
    let key = Json::Text("turn".to_owned());
    let fields = JsonMap::from([("session_id".to_owned(), key)]);
    JsonMap::from([("metadata".to_owned(), Json::Object(fields))])
}

#[test]
fn complexity_pipeline_boundaries() {
    let mut source = StdRng::seed_from_u64(419);
    let mut expected = StdRng::seed_from_u64(419);
    let shared: Mutex<&mut (dyn Rng + Send)> = Mutex::new(&mut source);
    let mut draw = Draw(&shared);
    assert_eq!(draw.next_u32(), expected.next_u32());
    assert_eq!(draw.next_u64(), expected.next_u64());
    let mut actual = [0_u8; 9];
    let mut bytes = [0_u8; 9];
    expected.fill_bytes(&mut bytes);
    draw.fill_bytes(&mut actual);
    assert_eq!(actual, bytes);
}

mod complexity_pipeline_behaviors;
