#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::openai_dispatch::completion;
use rstest::rstest;
use std::fs;
use std::path::Path;

#[test]
fn replays_the_openai_chat_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/openai_chat_reply");
    assert!(replay(&root) > 0);
}

#[rstest]
#[case::zero("0")]
#[case::fractional("0.001")]
fn replays_the_buffered_cost(#[case] cost: &str) {
    let body = format!(
        r#"{{
            "id":"chat-one","object":"chat.completion","created":1,"model":"up",
            "choices":[{{"index":0,"message":{{"role":"assistant","content":"A fig."}}}}],
            "usage":{{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,"cost":{cost}}}
        }}"#
    );
    let reply = completion(body.as_bytes(), Some("client")).unwrap();
    let wire = serde_json::to_value(reply).unwrap();
    let price = wire.pointer("/usage/cost").unwrap().as_number().unwrap();
    assert_eq!(price.to_string(), cost);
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
            b"buffered-search" | b"numeric" | b"quoted" | b"zero" | b"breakdown" | b"blank"
            | b"unknown" | b"null" => {
                check_buffered(name, &serde_json::to_string(&buffered.unwrap()).unwrap());
            }
            _ => {}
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
