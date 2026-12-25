use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_test_ports::refused_port::RefusedPort;

use super::hosted::{UPSTREAM, send};
use super::{error_body, indices};

#[tokio::test]
async fn the_cohere_family_reads_the_global_key_base_and_headers() {
    let answer = reply("200 OK", &[("content-type", "application/json")], UPSTREAM);
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let refused = RefusedPort::bind().expect("a refused port");
    let fallback = format!("http://{}", refused.address);
    let source = format!(
        "litellm_settings:\n  api_key: 'sk-global'\n  api_base: '{base}'\n  headers: {{x-global: present}}\nmodel_list: []\nenvironment_variables:\n  COHERE_API_BASE: \"{fallback}\"\n"
    );
    let body = r#"{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a","b"]}"#;
    let (status, bytes) = send(&source, body).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    assert_eq!(indices(&bytes), vec![1, 0]);
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /v2/rerank "), "{}", sent.line);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer sk-global"),
        "{}",
        sent.head
    );
    assert!(head.contains("x-global: present"), "{}", sent.head);
}
