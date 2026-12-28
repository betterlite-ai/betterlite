use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_completion::types::{AsyncAnswer, Deployment};
use rstest::rstest;

use super::{ANSWER, assert_bearer, installed, target};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{install_router, state_from};

#[rstest]
#[case::caller_request_timeout(r#","request_timeout":0.1"#, true)]
#[case::caller_timeout_wins(r#","timeout":5,"request_timeout":0.1"#, false)]
#[case::deployment_default("", false)]
#[tokio::test]
async fn assembled_router_selects_timeout_before_merging_deployment_params(
    #[case] options: &str,
    #[case] timed_out: bool,
) {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, timeout: 5, api_key: configured, api_base: 'http://{}/v1'}}\nrouter_settings:\n  num_retries: 0\n",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let request = serde_json::from_str(&format!(
        r#"{{"model":"chat","messages":[{{"role":"user","content":"hi"}}]{options}}}"#
    ))
    .unwrap();
    let result = router.acompletion(request, None, None).await;
    if timed_out {
        let Err(error) = result else {
            panic!("the caller's shorter deadline must expire before the response");
        };
        assert_eq!(error.class.metadata().status_code, 408);
    } else {
        assert!(matches!(result.unwrap(), AsyncAnswer::Response(_)));
    }
    assert_bearer(upstream, "configured");
    assert_eq!(
        state.executor.deployments[0].timeout,
        Duration::from_secs(5)
    );
}

#[tokio::test]
async fn routed_stream_keeps_the_selected_clients_slot_and_stream_deadline() {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let router = router_completion(&state).unwrap().completion;
    let clients = &router.parts.clients;
    let deployment = Deployment {
        model_name: "chat".to_owned(),
        model_info: serde_json::from_str(r#"{"id":"dep-one"}"#).unwrap(),
        litellm_params: serde_json::from_str(
            r#"{"model":"openai/gpt-4o","timeout":5,"stream_timeout":0.75,"max_parallel_requests":1}"#
        ).unwrap(),
    };
    let mut request = serde_json::from_str(r#"{"stream":true,"request_timeout":0.1}"#).unwrap();
    clients.update(&deployment, &mut request).unwrap();
    let expected = serde_json::from_str::<Json>("0.75").unwrap();
    assert_eq!(request.get("timeout"), Some(&expected));
    assert_eq!(request.get("stream_timeout"), Some(&expected));
    let Json::Object(blocking) = clients.sync_client(&deployment, &request) else {
        panic!("missing synchronous client");
    };
    let Json::Object(streaming) = clients.async_client(&deployment, &request) else {
        panic!("missing asynchronous client");
    };
    assert_eq!(
        blocking.get("client_type"),
        Some(&Json::Text("sync".to_owned()))
    );
    assert_eq!(
        streaming.get("client_type"),
        Some(&Json::Text("async".to_owned()))
    );
    let slot = clients.slot(&deployment, &request).unwrap().unwrap();
    assert!(clients.slot(&deployment, &request).is_err());
    slot.release();
}

#[tokio::test]
async fn direct_stream_uses_the_completion_timeout() {
    let events = concat!(
        r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"delayed"},"finish_reason":"stop"}]}"#,
        "\n\ndata: [DONE]\n\n"
    );
    let response = reply("200 OK", &[("content-type", "text/event-stream")], events);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let state = installed(upstream.address);
    let request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],
        "api_base":"http://{}/v1","api_key":"direct-key","stream":true,"timeout":5,"stream_timeout":0.1}}"#,
        upstream.address
    )).unwrap();
    let answer = target(&state).call(request, None).await.unwrap();
    let CallOutcome::ChatStream(stream) = answer else {
        panic!("the delayed upstream should return a stream");
    };
    assert!(
        serde_json::to_string(&stream.model_response)
            .unwrap()
            .contains("delayed")
    );
    assert_bearer(upstream, "direct-key");
}
