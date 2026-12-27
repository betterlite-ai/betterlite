#![cfg(test)]

use std::fs;
use std::path::Path;
use std::str;

use betterlite_provider::bedrock_dispatch::frames::projection::consolidate;
use betterlite_provider::openai_dispatch::{QuotedCost, completion};
use futures_executor::block_on;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};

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
        let fragments = data
            .chunks(7)
            .map(|part| Ok(part.to_vec()))
            .collect::<Vec<_>>();
        let output = consolidate(stream::iter(fragments).boxed());
        let frames = block_on(output.try_collect::<Vec<_>>());
        match name {
            b"invalid-truncated" | b"invalid-fields" => {
                buffered.unwrap_err();
            }
            b"numeric" | b"quoted" | b"zero" | b"null" | b"breakdown" | b"blank" | b"unknown" => {
                let body = serde_json::to_string(&buffered.unwrap()).unwrap();
                check_buffered(name, &body);
            }
            b"stream-correction" | b"stream-empty" | b"stream-content" | b"stream-eof"
            | b"stream-no-report" | b"stream-revised" => check_stream(name, &frames.unwrap()),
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

fn check_stream(name: &[u8], frames: &[Vec<u8>]) {
    let (done, events) = frames.split_last().unwrap();
    assert_eq!(done.as_slice(), b"data: [DONE]\n\n");
    let content = str::from_utf8(events.first().unwrap()).unwrap();
    assert!(content.contains(r#""search_results":[]"#), "{content}");
    if name == b"stream-no-report" {
        assert_eq!(events.len(), 1);
        assert!(!content.contains("usage"));
        return;
    }
    let (last, visible) = events.split_last().unwrap();
    let earlier = String::from_utf8(visible.concat()).unwrap();
    assert!(!earlier.contains("usage"), "{earlier}");
    assert!(earlier.contains(r#""finish_reason":"stop""#), "{earlier}");
    let summary = str::from_utf8(last).unwrap();
    assert!(summary.contains(r#""choices":[]"#), "{summary}");
    assert!(summary.contains(r#""prompt_tokens":5"#), "{summary}");
    if name == b"stream-revised" {
        assert!(earlier.contains("logprobs"), "{earlier}");
        assert!(summary.contains(r#""total_tokens":8"#), "{summary}");
        assert!(summary.contains(r#""cost":0.1"#), "{summary}");
        return;
    }
    assert_eq!(visible.len(), 2);
    assert!(summary.contains(r#""total_tokens":7"#), "{summary}");
    let price = match name {
        b"stream-correction" => {
            assert!(summary.contains(r#""cached_tokens":4"#), "{summary}");
            assert!(summary.contains(r#""reasoning_tokens":1"#), "{summary}");
            "0"
        }
        b"stream-empty" => r#"" 0.00019 ""#,
        b"stream-eof" => r#""  ""#,
        _ => r#""unpriced""#,
    };
    assert!(summary.contains(&format!(r#""cost":{price}"#)), "{summary}");
}
