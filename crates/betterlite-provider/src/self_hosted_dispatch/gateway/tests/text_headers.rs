#![cfg(test)]

use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{NO_SETTINGS, catalog, chat, client, deployment, http_of, serve_reply, server_runtime};
use crate::prepared::PreparedRequest;
use crate::prepared::body::headers::wire::sources_map;
use crate::prepared::tests::text_headers as fixture;
use crate::provider::Provider;
use crate::self_hosted_dispatch::{SelfHosted, SelfHostedPrepared, native::NativeCall};

#[tokio::test]
async fn hosted_vllm() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let operation = chat(Some("g"), false);
    let prepared = fixture::supplied(&operation)
        .scope(async {
            Provider::SelfHosted(SelfHosted::HostedVllm)
                .prepare(&operation, &built, &catalog())
                .unwrap()
        })
        .await;
    let sent = http_of(&prepared);
    fixture::wire(&sent.headers, &sent.body);
}

#[rstest]
#[case::generate(
    SelfHosted::Ollama,
    r#"{"response":"hi","prompt_eval_count":2,"eval_count":1}"#
)]
#[case::chat(SelfHosted::OllamaChat,r#"{"message":{"role":"assistant","content":"hi"},"done":true,"done_reason":"stop","prompt_eval_count":2,"eval_count":1}"#)]
#[tokio::test(flavor = "multi_thread")]
async fn ollama_delayed_send(
    #[case] member: SelfHosted,
    #[case] reply: &'static str,
    #[values(false, true)] stream: bool,
) {
    use betterlite_openai::text_completion_execution::http::headers::Headers;
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let built = deployment(&base, Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(member);
    let operation = chat(Some("g"), stream);
    let mut supplied = fixture::supplied(&operation);
    let extras: Headers = serde_json::from_str(
        r#"{"X-Mcp-Auth":"mcp-sentinel","x-scope":"first","X-Scope":"second"}"#,
    )
    .unwrap();
    supplied.merged.extend(extras);
    let prepared = supplied
        .scope(async { provider.prepare(&operation, &built, &catalog()).unwrap() })
        .await;
    assert_private(&prepared);
    let mut serving = JoinSet::new();
    serving.spawn(serve_reply(listener, "application/json", reply));
    let transport = client();
    let upstream = provider
        .execute(&transport, &prepared, &built)
        .await
        .unwrap();
    drop(upstream);
    let sent = serving.join_next().await.unwrap().unwrap();
    let (head, body) = sent.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("cookie: credential-sentinel"));
    assert!(head.contains("x-mcp-auth: mcp-sentinel"));
    assert!(head.contains("authorization: Bearer sk-own"));
    assert!(head.contains("x-trace: visible"));
    let values: Vec<_> = head
        .lines()
        .filter_map(|line| line.strip_prefix("x-scope: "))
        .collect();
    assert_eq!(values, ["first", "second"]);
    fixture::clean(body.as_bytes());
    assert!(!body.contains("mcp-sentinel"));
}

fn assert_private(prepared: &PreparedRequest) {
    let PreparedRequest::SelfHosted(SelfHostedPrepared::Native(NativeCall::Chat(call))) = prepared
    else {
        panic!("expected native chat")
    };
    fixture::private(&call.request);
    let debug = format!("{prepared:?}");
    assert!(!debug.contains("credential-sentinel"));
    assert!(!debug.contains("mcp-sentinel"));
    let headers = sources_map(call.headers.clone()).unwrap();
    assert!(headers["cookie"].is_sensitive());
    assert!(headers["x-mcp-auth"].is_sensitive());
    assert!(headers["authorization"].is_sensitive());
    assert!(!format!("{headers:?}").contains("mcp-sentinel"));
}
