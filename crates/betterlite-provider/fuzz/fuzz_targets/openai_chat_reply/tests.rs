#![cfg(test)]

use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::openai_dispatch::{QuotedCost, completion};
use std::fs;
use std::path::Path;

#[test]
fn replays_the_openai_chat_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/openai_chat_reply");
    assert!(replay(&root) > 0);
    let padded = QuotedCost::from(String::from(" 0.00019 "));
    assert_eq!(padded.amount.unwrap().to_string(), "0.00019");
    assert!(QuotedCost::from(String::from("  ")).amount.is_none());
    assert!(QuotedCost::from(String::from("unpriced")).amount.is_none());
}

fn replay(root: &Path) -> usize {
    let mut count = 0_usize;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let data = fs::read(&path).unwrap();
        let name = path.file_name().unwrap().as_encoded_bytes();
        if name.starts_with(b"frame-") {
            check_frame(name, &data);
        } else {
            let buffered = completion(&data, Some("client"));
            if matches!(name, b"invalid-truncated" | b"invalid-fields") {
                buffered.unwrap_err();
            } else {
                let body = serde_json::to_string(&buffered.unwrap()).unwrap();
                check_buffered(name, &body);
            }
        }
        count = count.saturating_add(1);
    }
    count
}

fn check_buffered(name: &[u8], body: &str) {
    assert!(body.contains(r#""model":"client""#), "{body}");
    assert!(body.contains(r#""file_id":"fig""#), "{body}");
    assert!(body.contains(r#""refusal":null"#), "{body}");
    assert!(body.contains(r#""service_tier":"default""#), "{body}");
    assert!(body.contains(r#""total_tokens":7"#), "{body}");
    let expected = match name {
        b"numeric" => "0.00250000000000000001",
        b"quoted" => r#"" 0.00019 ""#,
        b"zero" => "0",
        b"breakdown" => r#"{"total_cost":0.125}"#,
        b"blank" => r#""  ""#,
        b"unknown" => r#""unpriced""#,
        _ => {
            assert!(!body.contains(r#""cost""#), "{body}");
            return;
        }
    };
    assert!(body.contains(&format!(r#""cost":{expected}"#)), "{body}");
}

fn check_frame(name: &[u8], data: &[u8]) {
    let projected = frame(data, "client", true, UsageMode::Typed)
        .unwrap()
        .unwrap();
    let text = serde_json::to_string(&projected).unwrap();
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
        assert!(text.contains(r#""cost":0"#), "{text}");
        assert!(text.contains(r#""cached_tokens":3"#), "{text}");
        assert!(text.contains(r#""reasoning_tokens":2"#), "{text}");
        assert!(
            frame(data, "client", false, UsageMode::Typed)
                .unwrap()
                .is_none()
        );
    }
}
