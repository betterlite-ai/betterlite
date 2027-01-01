#![cfg(test)]

use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use rstest::rstest;

use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_calls::tests::{failing_upstream, fallback_config, installed};

const ARGS: &str = r#"{"model":"primary","method":"POST","endpoint":"chat/completions","json":{"model":"primary","messages":[{"role":"user","content":"hi"}]}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

// primary answers 500 and its fallback backup answers 401: only a call that carries the request's logging object cools backup
#[rstest]
#[case::with_a_handle(true, 1)]
#[case::without_a_handle(false, 0)]
#[tokio::test]
async fn generic_fallback_cooldown_walk(#[case] logged: bool, #[case] failures: i64) {
    let primary = failing_upstream(r#"{"error":"upstream broke"}"#);
    let denied = reply("401 fixture", &JSON_HEADERS, r#"{"error":"denied"}"#);
    let backup = serve(denied, Duration::ZERO).unwrap();
    let models = ["hosted_vllm/primary-model", "hosted_vllm/backup-model"];
    let state = installed(&fallback_config(models, primary.address, backup.address));
    let calls = router_calls(&state).unwrap();
    let request = GenericRequest {
        call_type: ALLM_PASSTHROUGH_ROUTE.to_owned(),
        args: serde_json::from_str(ARGS).unwrap(),
        logging: logged.then(|| logging(0.0)),
        caller: None,
    };
    calls.generic.generic_call(request).await.err().unwrap();
    let cooldowns = &state.token_limits.as_ref().unwrap().cooldowns;
    assert_eq!(
        cooldowns.counters.failures_for_minute("backup-one"),
        failures
    );
    let cooling = cooldowns
        .local_cooling_ids(&[String::from("backup-one")])
        .unwrap();
    assert_eq!(cooling.len(), usize::try_from(failures).unwrap());
}
