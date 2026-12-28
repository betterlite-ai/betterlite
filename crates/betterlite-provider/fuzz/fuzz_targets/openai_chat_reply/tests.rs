#![cfg(test)]

use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::openai_dispatch::{QuotedCost, completion};
use betterlite_provider::stream_frames::ProviderOrigin;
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
        let buffered = completion(&data, Some("client"));
        let streamed = frame(&data, "client", true, UsageMode::Typed);
        match name {
            b"frame-search" | b"frame-final-usage" => {
                check_frame(name, &data, &streamed.unwrap().unwrap());
            }
            b"frame-cost-only" => {
                let projected = streamed.unwrap().unwrap();
                let cost: Json = serde_json::from_str("0.0007").unwrap();
                assert_eq!(frame_usage(&projected).get("cost"), Some(&cost));
            }
            b"invalid-truncated" | b"invalid-fields" => {
                buffered.unwrap_err();
            }
            b"numeric" | b"quoted" | b"zero" | b"breakdown" | b"blank" | b"unknown" | b"null" => {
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
        let usage = frame_usage(projected);
        assert!(matches!(usage.get("cost"), Some(Json::Number(cost)) if cost.as_u64() == Some(0)));
        assert!(text.contains(r#""cached_tokens":3"#), "{text}");
        assert!(text.contains(r#""reasoning_tokens":2"#), "{text}");
        assert!(
            frame(data, "client", false, UsageMode::Typed)
                .unwrap()
                .is_none()
        );
    }
}

fn frame_usage(projected: &Json) -> &JsonObject {
    let Json::Object(body) = projected else {
        panic!("expected a usage frame");
    };
    let Some(Json::Object(usage)) = body.get("usage") else {
        panic!("missing usage");
    };
    usage
}

#[test]
fn replays_the_reported_cost_correction() {
    let origin = ProviderOrigin::new("openai");
    let initial = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"Plu"}}],"usage":{"cost":0.001}}"#;
    let interim = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"to"}}],"usage":{"cost":null}}"#;
    let correction = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"."}}],"usage":{"cost":0}}"#;
    let totals = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3,"total_tokens":11,"cost":null}}"#;
    let [first, middle, second, final_frame] = [
        initial.as_slice(),
        interim.as_slice(),
        correction.as_slice(),
        totals.as_slice(),
    ]
    .map(|event| {
        origin
            .project_frame(event, "client", true)
            .unwrap()
            .unwrap()
    });
    let first_text = serde_json::to_string(&first).unwrap();
    let middle_text = serde_json::to_string(&middle).unwrap();
    let second_text = serde_json::to_string(&second).unwrap();
    assert!(first_text.contains(r#""content":"Plu""#));
    assert!(middle_text.contains(r#""content":"to""#));
    assert!(second_text.contains(r#""content":".""#));
    assert!(!first_text.contains(r#""usage""#));
    assert!(!middle_text.contains(r#""usage""#));
    assert!(!second_text.contains(r#""usage""#));
    let usage = frame_usage(&final_frame);
    assert!(matches!(usage.get("cost"), Some(Json::Number(cost)) if cost.as_u64() == Some(0)));
    assert!(
        matches!(usage.get("total_tokens"), Some(Json::Number(count)) if count.as_u64() == Some(11))
    );
}
