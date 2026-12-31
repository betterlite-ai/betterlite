use std::net::SocketAddr;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};

use super::cooldown_selection::cooldown_state;
use super::{ANSWER_JSON, json, json_request, model_of, object_fields, router_completion};
use crate::app::inference::attempt_metadata::tests::logging;

const SERVER_ERROR: &str = r#"{"error":{"message":"failed","type":"server_error"}}"#;
const BAD_KEY: &str = r#"{"error":{"message":"invalid key","type":"invalid_request_error","code":"invalid_api_key"}}"#;
const PRIMARY: &str = r#"{"model":"primary","messages":[{"role":"user","content":"hi"}]}"#;
const BACKUP: &str = r#"{"model":"backup","messages":[{"role":"user","content":"hi"}]}"#;
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

fn config(address: SocketAddr) -> String {
    format!(
        "model_list:
  - model_name: primary
    model_info: {{id: dep-primary}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: primary-key}}
  - model_name: backup
    model_info: {{id: dep-backup}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{address}/v1', api_key: backup-key}}
router_settings:
  num_retries: 0
  cooldown_time: 30.0
  fallbacks: [{{primary: [backup]}}]
"
    )
}

#[tokio::test]
async fn fallback_cooldown_counts_the_failed_backup_once_and_blocks_the_next_pick() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("401 Unauthorized", &HEADERS, BAD_KEY),
    ])
    .unwrap();
    let state = cooldown_state(&config(upstream.address));
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let error = completion
        .acompletion(json_request(PRIMARY), Some(&handle), None)
        .await
        .err()
        .unwrap();
    let requests = upstream.finish().unwrap();
    assert_eq!(model_of(&json_request(&requests[0].body)), "gpt-4o");
    assert_eq!(model_of(&json_request(&requests[1].body)), "gpt-4o-mini");
    assert_eq!(error.class.metadata().status_code, 500);
    assert_eq!(error.failed_deployment_id.as_deref(), Some("dep-primary"));
    assert!(!should_run_logging(
        &handle.state.lock().unwrap(),
        LoggingEvent::AsyncFailure
    ));
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = [String::from("dep-backup")];
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 1);
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
    let blocked = completion
        .acompletion(json_request(BACKUP), None, None)
        .await
        .err()
        .unwrap();
    let facts = blocked.no_deployment.unwrap();
    assert_eq!(facts.error_type, "all_deployments_in_cooldown");
    assert_eq!(facts.cooldown_time.to_bits(), 30.0_f64.to_bits());
}

#[tokio::test]
async fn fallback_cooldown_rejected_override_leaves_the_configured_backup_available() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("401 Unauthorized", &HEADERS, BAD_KEY),
        reply("200 OK", &HEADERS, ANSWER_JSON),
    ])
    .unwrap();
    let source = config(upstream.address)
        .replace("[backup]", "[{model: backup, api_key: invalid-override}]");
    let state = cooldown_state(&source);
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let error = completion
        .acompletion(json_request(PRIMARY), Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    {
        let logged = handle.state.lock().unwrap();
        let info = object_fields(&logged.litellm_params["model_info"]);
        assert_eq!(info["original_model_id"], json(r#""dep-backup""#));
        assert_ne!(info["id"], info["original_model_id"]);
    }
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 0);
    completion
        .acompletion(json_request(BACKUP), None, None)
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert!(sent[1].head.contains("Bearer invalid-override"));
    assert!(sent[2].head.contains("Bearer backup-key"));
}
