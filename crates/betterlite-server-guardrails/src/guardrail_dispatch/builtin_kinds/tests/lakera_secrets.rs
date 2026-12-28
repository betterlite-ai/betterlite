use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::prompt_request;
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{caller, install, runtime};

const BASE_NAME: &str = "LAKERA_API_BASE";

// only the manager holds LAKERA_API_BASE, so a call that reaches the mock took its base from ClassPorts' LiveSecrets
async fn managed_base(kind: &str, mode: &str, answer: &str) -> (Arc<LiveGuardrail>, Serving) {
    let headers = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &headers, answer), Duration::ZERO).unwrap();
    let reader = Arc::new(RecordingReader::default());
    let base = format!("http://{}", upstream.address);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(BASE_NAME.to_owned(), base);
    let mut settings = ports();
    let hosted = Some(vec![BASE_NAME.to_owned()]);
    settings.secrets = live_with_reader(reader, hosted, Arc::default());
    let (held, store) = runtime(settings);
    let params = format!(
        r#"{{"guardrail":"{kind}","mode":"{mode}","default_on":true,"api_key":"test-key"}}"#
    );
    install(&held, kind, &params).await;
    let guardrail = GuardrailClasses::new(held, store).live(kind).await.unwrap();
    (guardrail, upstream)
}

#[tokio::test]
async fn lakera_secrets_v2_sends_its_pre_call_scan_to_the_managed_base() {
    let clean = r#"{"flagged":false,"breakdown":[],"payload":[]}"#;
    let (guardrail, upstream) = managed_base("lakera_v2", "pre_call", clean).await;
    let mut data = prompt_request("hello");
    guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    assert!(
        request.line.starts_with("POST /v2/guard "),
        "{}",
        request.line
    );
}

#[tokio::test]
async fn lakera_secrets_legacy_sends_its_moderation_call_to_the_managed_base() {
    let clean = r#"{"results":[{"flagged":false}]}"#;
    let (guardrail, upstream) = managed_base("lakera", "during_call", clean).await;
    let mut data = prompt_request("hello");
    guardrail
        .moderation(None, &mut data, "completion")
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    let line = &request.line;
    assert!(line.starts_with("POST /v1/prompt_injection "), "{line}");
}
