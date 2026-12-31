use std::net::SocketAddr;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};

use super::cooldown_selection::cooldown_state;
use super::{json_request, model_of, router_completion};
use crate::app::inference::attempt_metadata::tests::logging;

const SERVER_ERROR: &str = r#"{"error":{"message":"failed","type":"server_error"}}"#;
const BAD_KEY: &str = r#"{"error":{"message":"invalid key","type":"invalid_request_error","code":"invalid_api_key"}}"#;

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
    let headers = [("content-type", "application/json")];
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &headers, SERVER_ERROR),
        reply("401 Unauthorized", &headers, BAD_KEY),
    ])
    .unwrap();
    let state = cooldown_state(&config(upstream.address));
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let primary =
        json_request(r#"{"model":"primary","messages":[{"role":"user","content":"hi"}]}"#);
    let error = completion
        .acompletion(primary, Some(&handle), None)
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
    let backup = json_request(r#"{"model":"backup","messages":[{"role":"user","content":"hi"}]}"#);
    let blocked = completion
        .acompletion(backup, None, None)
        .await
        .err()
        .unwrap();
    let facts = blocked.no_deployment.unwrap();
    assert_eq!(facts.error_type, "all_deployments_in_cooldown");
    assert_eq!(facts.cooldown_time.to_bits(), 30.0_f64.to_bits());
}
