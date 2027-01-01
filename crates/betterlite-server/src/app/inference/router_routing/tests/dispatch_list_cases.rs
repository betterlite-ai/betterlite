#![cfg(test)]

use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use tokio::task::JoinSet;

use super::{installed, routing_for};
use crate::messages_call::outcome::MessagesRouting as _;

// each route type reaches the upstream with its own method and path, which only its own call type's executor sends
#[rstest]
#[case::create("acreate_skill", "claude-account-1", "POST /v1/skills ")]
#[case::list("alist_skills", "claude-account-1", "GET /v1/skills ")]
#[case::get("aget_skill", "claude-account-1", "GET /v1/skills/skill_1 ")]
#[case::delete("adelete_skill", "claude-account-1", "DELETE /v1/skills/skill_1 ")]
#[case::ocr("aocr", "scan", "POST /v1/ocr ")]
#[tokio::test]
async fn dispatch_list_reaches_each_route_under_its_own_name(
    #[case] route: &'static str,
    #[case] model: &str,
    #[case] line: &str,
) {
    let headers = [("content-type", "application/json")];
    let mock = serve(reply("200 OK", &headers, "{}"), Duration::ZERO).unwrap();
    let address = mock.address;
    let source = format!(
        "model_list:\n  - model_name: claude-account-1\n    litellm_params: {{model: anthropic/claude-sonnet-4-5, api_key: sk-a, api_base: 'http://{address}'}}\n  - model_name: scan\n    litellm_params: {{model: mistral/mistral-ocr-latest, api_key: sk-m, api_base: 'http://{address}/v1'}}\n"
    );
    let state = installed(&source);
    let data = format!(
        r#"{{"model":"{model}","skill_id":"skill_1","document":{{"type":"document_url","document_url":"https://example.org/a.pdf"}}}}"#
    );
    let routing = routing_for(route, &state);
    let _outcome = routing
        .route_call(serde_json::from_str(&data).unwrap(), false, None)
        .await;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || mock.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with(line), "{}", sent.line);
}
