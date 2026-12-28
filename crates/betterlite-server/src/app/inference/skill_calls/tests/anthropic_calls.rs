use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;

use super::super::{SkillCalls, error::SkillCallError};
use super::support::{
    arguments, field, file_marker, logging_state, number, object, state_for, text, text_field,
};

const SKILL_JSON: &str = r#"{"id":"skill_1","created_at":"2025-01-01T00:00:00Z","display_title":"Demo","latest_version":"1","source":"custom","type":"skill","updated_at":"2025-01-01T00:00:01Z","description":"Desc"}"#;
const LIST_JSON: &str = r#"{"data":[{"id":"skill_1","created_at":"2025-01-01T00:00:00Z","source":"custom","updated_at":"2025-01-01T00:00:01Z"}],"next_page":null,"has_more":false}"#;
const DELETE_JSON: &str = r#"{"id":"skill_1","type":"skill_deleted"}"#;

fn json_reply(body: &str) -> Vec<u8> {
    reply("200 OK", &[("content-type", "application/json")], body)
}

#[tokio::test]
async fn anthropic_create_sends_multipart_files_with_the_configured_key() {
    let serving = serve(json_reply(SKILL_JSON), Duration::ZERO).expect("the fixture serves");
    let state = state_for(&format!("http://{}", serving.address), "config-key", None);
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let files = Json::List(vec![file_marker("skill.zip", Some("application/zip"))]);
    let args = arguments(&[("display_title", text("Demo")), ("files", files)]);

    let answer = calls
        .create(args, &mut log, vec![b"archive-bytes".to_vec()])
        .await
        .expect("the skill is created");

    assert_eq!(text_field(&answer, "id"), "skill_1");
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /v1/skills "), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("x-api-key: config-key"), "{}", sent.head);
    assert!(
        head.contains("content-type: multipart/form-data; boundary="),
        "{}",
        sent.head
    );
    assert!(
        sent.body.contains("name=\"display_title\""),
        "{}",
        sent.body
    );
    assert!(sent.body.contains("Demo"), "{}", sent.body);
    assert!(sent.body.contains("name=\"files[]\""), "{}", sent.body);
    assert!(
        sent.body.contains("filename=\"skill.zip\""),
        "{}",
        sent.body
    );
    assert!(sent.body.contains("application/zip"), "{}", sent.body);
    assert!(sent.body.contains("archive-bytes"), "{}", sent.body);
}

#[tokio::test]
async fn argument_api_key_and_api_base_override_configured_credentials() {
    let serving = serve(json_reply(SKILL_JSON), Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let state = state_for("http://127.0.0.1:1", "config-key", None);
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[
        ("api_key", text("override-key")),
        ("api_base", text(&base)),
        ("display_title", text("Demo")),
    ]);

    let answer = calls
        .create(args, &mut log, Vec::new())
        .await
        .expect("the skill is created");

    assert_eq!(text_field(&answer, "id"), "skill_1");
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /v1/skills "), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("x-api-key: override-key"), "{}", sent.head);
    assert!(!head.contains("config-key"), "{}", sent.head);
}

#[tokio::test]
async fn anthropic_list_sends_the_query_parameters() {
    let serving = serve(json_reply(LIST_JSON), Duration::ZERO).expect("the fixture serves");
    let state = state_for(&format!("http://{}", serving.address), "config-key", None);
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[
        ("limit", number(5)),
        ("page", text("p2")),
        ("source", text("custom")),
        ("after_id", text("a")),
        ("before_id", text("b")),
    ]);

    let answer = calls.list(args, &mut log).await.expect("the skills list");

    let Json::List(data) = field(&answer, "data") else {
        panic!("data is not a list");
    };
    assert_eq!(data.len(), 1);
    assert_eq!(text_field(&data[0], "id"), "skill_1");
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("GET /v1/skills?"), "{}", sent.line);
    assert!(sent.line.contains("limit=5"), "{}", sent.line);
    assert!(sent.line.contains("page=p2"), "{}", sent.line);
    assert!(sent.line.contains("source=custom"), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("x-api-key: config-key"), "{}", sent.head);
}

#[tokio::test]
async fn anthropic_get_reaches_the_skill_path() {
    let serving = serve(json_reply(SKILL_JSON), Duration::ZERO).expect("the fixture serves");
    let state = state_for(&format!("http://{}", serving.address), "config-key", None);
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let headers = object(&[("x-extra", text("yes"))]);
    let args = arguments(&[("skill_id", text("skill_1")), ("extra_headers", headers)]);

    let answer = calls.get(args, &mut log).await.expect("the skill");

    assert_eq!(text_field(&answer, "id"), "skill_1");
    assert_eq!(text_field(&answer, "display_title"), "Demo");
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line.starts_with("GET /v1/skills/skill_1 "),
        "{}",
        sent.line
    );
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("x-api-key: config-key"), "{}", sent.head);
    assert!(head.contains("x-extra: yes"), "{}", sent.head);
}

#[tokio::test]
async fn anthropic_delete_reaches_the_skill_path() {
    let serving = serve(json_reply(DELETE_JSON), Duration::ZERO).expect("the fixture serves");
    let state = state_for(&format!("http://{}", serving.address), "config-key", None);
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[("skill_id", text("skill_1"))]);

    let answer = calls.delete(args, &mut log).await.expect("the deletion");

    assert_eq!(text_field(&answer, "id"), "skill_1");
    assert_eq!(text_field(&answer, "type"), "skill_deleted");
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line.starts_with("DELETE /v1/skills/skill_1 "),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn upstream_404_keeps_the_status_and_provider_message() {
    let body = r#"{"error":"missing skill"}"#;
    let serving = serve(
        reply(
            "404 Not Found",
            &[("content-type", "application/json")],
            body,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let state = state_for(&format!("http://{}", serving.address), "config-key", None);
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[("skill_id", text("missing"))]);

    let error: SkillCallError = calls.get(args, &mut log).await.unwrap_err();

    assert_eq!(error.status, 404);
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(
        error.message,
        "anthropic: the provider could not find the requested resource"
    );
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line.starts_with("GET /v1/skills/missing "),
        "{}",
        sent.line
    );
}
