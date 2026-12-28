#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::openai_dispatch::completion;
use std::fs;
use std::path::Path;

#[test]
fn replays_the_openai_chat_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/openai_chat_reply");
    assert!(replay(&root) > 0);
}

fn replay(root: &Path) -> usize {
    let mut count = 0_usize;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let data = fs::read(&path).unwrap();
        let name = path.file_name().unwrap().as_encoded_bytes();
        let buffered = completion(&data, Some("client"));
        let streamed = frame(&data, "client", true, UsageMode::Typed);
        match name {
            b"frame-search" | b"frame-final-usage" => {
                check_frame(name, &data, &streamed.unwrap().unwrap());
            }
            b"invalid-truncated" | b"invalid-fields" => {
                buffered.unwrap_err();
            }
            b"buffered-search" => {
                check_buffered(&serde_json::to_string(&buffered.unwrap()).unwrap());
            }
            _ => {}
        }
        count = count.saturating_add(1);
    }
    count
}

fn check_buffered(body: &str) {
    assert!(body.contains(r#""model":"client""#), "{body}");
    assert!(body.contains(r#""file_id":"fig""#), "{body}");
    assert!(body.contains(r#""refusal":null"#), "{body}");
    assert!(body.contains(r#""service_tier":"default""#), "{body}");
    assert!(body.contains(r#""total_tokens":7"#), "{body}");
}

fn check_frame(name: &[u8], data: &[u8], projected: &Json) {
    let text = serde_json::to_string(projected).unwrap();
    if name == b"frame-search" {
        assert!(
            text.contains(r#""provider_specific_fields":{"search_results":[{"file_id":"fig"}]}"#),
            "{text}"
        );
        assert!(
            text.contains(r#""reasoning_content":"Thinking it over.""#),
            "{text}"
        );
        assert!(text.contains(r#""content":"A fig.""#), "{text}");
    } else {
        assert!(text.contains(r#""cached_tokens":3"#), "{text}");
        assert!(text.contains(r#""reasoning_tokens":2"#), "{text}");
        assert!(
            frame(data, "client", false, UsageMode::Typed)
                .unwrap()
                .is_none()
        );
    }
}
