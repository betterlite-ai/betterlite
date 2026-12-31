#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::logging_failure::FailureClock;
use betterlite_router::cooldown_policy::failed_call::CallWindow;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, Method};
use rstest::rstest;
use url::Url;

use super::attach;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::tests::state_from;

struct Clock;

impl FailureClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::from_timestamp(1_800_000_000, 0)
            .unwrap()
            .fixed_offset()
    }
}

async fn probe(client: &ProxiedClient, base: &str, method: Method) {
    let request = OutboundRequest {
        method,
        url: Url::parse(base).unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::from_secs(10),
    };
    let reply = client.send_following(request).await.unwrap();
    assert_eq!(reply.buffered(16).await.unwrap().status, 200);
}

#[rstest]
#[case::metadata(Method::GET, "/metadata")]
#[case::cache_creation(Method::POST, "/locations/us-central1/cachedContents")]
#[case::custom_proxy(Method::POST, "/models/gemini:cachedContents")]
#[tokio::test]
async fn vertex_preparation_and_other_calls_leave_the_attempt_clock_alone(
    #[case] method: Method,
    #[case] path: &str,
) {
    let upstream = serve_each(vec![reply("200 OK", &[], "{}"); 3]).unwrap();
    let base = format!("http://{}", upstream.address);
    let yaml = format!(
        "model_list:\n  - model_name: backup\n    litellm_params: {{model: vertex_ai/gemini-2.5-flash, api_base: '{base}', api_key: test-key}}"
    );
    let state = state_from(&yaml, &BTreeMap::new());
    let shared = state.chat_calls().unwrap();
    let row = &state.executor.deployments[0];
    let handle = logging(0.0_f64);
    let (timed, _) = attach(Arc::clone(&shared), row, Some((&handle, Arc::new(Clock))));
    let client = &timed.executor.client;
    probe(client, &format!("{base}{path}"), method).await;
    probe(&shared.executor.client, &base, Method::POST).await;
    {
        let before = handle.state.lock().unwrap();
        assert!(
            !before
                .model_call_details
                .contains_key("api_call_start_time")
        );
    }
    probe(client, &base, Method::POST).await;
    let logged = handle.state.lock().unwrap();
    assert_eq!(
        CallWindow::from_logging(&logged, None).started,
        Some(Clock.now())
    );
    assert_eq!(upstream.finish().unwrap().len(), 3);
}
