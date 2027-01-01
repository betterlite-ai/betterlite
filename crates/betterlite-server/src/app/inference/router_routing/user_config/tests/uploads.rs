#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_ocr::ocr_input::OcrDocumentInput;

use super::{OCR, UNREACHABLE, call_failure, map, proxy, serving, user_config, user_config_router};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::skill_calls::executors::BLOBS_KEY;

const SKILL: &str = r#"{"id":"skill_1","created_at":"2025-01-01T00:00:00Z","display_title":"Demo","latest_version":"1","source":"custom","type":"skill","updated_at":"2025-01-01T00:00:01Z","description":"Desc"}"#;

#[tokio::test]
async fn ocr_reads_only_the_registered_document_on_the_user_router() {
    let upstream = serving("application/json", OCR);
    let state = proxy(UNREACHABLE);
    let calls = router_calls(&state).unwrap();
    let pdf = |bytes: &[u8]| OcrDocumentInput::Bytes {
        bytes: bytes.to_vec(),
        file_name: Some("document.pdf".to_owned()),
        mime_type: Some("application/pdf".to_owned()),
    };
    let other = calls.uploads.ocr.insert("scan", pdf(b"other document"));
    let held = calls.uploads.ocr.insert("scan", pdf(b"%PDF-1.4"));
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("scan", "mistral/mistral-ocr-latest", &base);
    let data = map(&format!(
        r#"{{"model":"scan","litellm_call_id":"scan","document":{{"type":"file","file":"{}"}}}}"#,
        held.key
    ));
    user_config_router(&state, None)
        .route("aocr", config, data, None)
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    let fields = map(&request.body);
    let url = fields
        .get("document")
        .and_then(|doc| doc.get("document_url"));
    assert_eq!(
        url.and_then(JsonValue::as_str),
        Some("data:application/pdf;base64,JVBERi0xLjQ=")
    );
    assert!(!request.body.contains(&held.key));
    calls.uploads.ocr.get(&other.key).unwrap();
    calls.uploads.ocr.get(&held.key).unwrap();
}

#[tokio::test]
async fn skill_creation_reads_the_routes_files_on_the_user_router() {
    let upstream = serving("application/json", SKILL);
    let state = proxy(UNREACHABLE);
    let calls = router_calls(&state).unwrap();
    let blobs = vec![b"archive-bytes".to_vec()];
    let held = calls.uploads.skills.insert("create", blobs);
    let base = format!("http://{}", upstream.address);
    let config = user_config("skills", "anthropic/claude-sonnet-4-5", &base);
    let mut data = map(
        r#"{"model":"skills","custom_llm_provider":"anthropic","litellm_call_id":"create","display_title":"Demo","files":[{"$file":{"name":"skill.zip","blob":0,"content_type":"application/zip"}}]}"#,
    );
    data.insert(BLOBS_KEY.to_owned(), JsonValue::String(held.key.clone()));
    user_config_router(&state, None)
        .route("acreate_skill", config, data, None)
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    assert!(
        request.line.starts_with("POST /v1/skills "),
        "{}",
        request.line
    );
    assert!(request.body.contains("skill.zip"), "{}", request.body);
    assert!(request.body.contains("archive-bytes"), "{}", request.body);
    assert!(!request.body.contains(BLOBS_KEY));
    calls.uploads.skills.get(&held.key).unwrap();
}

#[tokio::test]
async fn an_upload_key_from_another_call_is_not_shared() {
    let state = proxy(UNREACHABLE);
    let calls = router_calls(&state).unwrap();
    let held = calls
        .uploads
        .skills
        .insert("original", vec![b"archive".to_vec()]);
    let config = user_config(
        "skills",
        "anthropic/claude-sonnet-4-5",
        "http://127.0.0.1:1",
    );
    let mut data = map(r#"{"model":"skills","litellm_call_id":"other"}"#);
    data.insert(BLOBS_KEY.to_owned(), JsonValue::String(held.key.clone()));
    let result = user_config_router(&state, None)
        .route("acreate_skill", config, data, None)
        .await;
    let (_, message) = call_failure(result);
    assert!(message.contains("missing upload"), "{message}");
    calls.uploads.skills.get(&held.key).unwrap();
}
