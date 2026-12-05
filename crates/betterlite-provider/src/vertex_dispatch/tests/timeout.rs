#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::time::{Duration, Instant};

use betterlite_vertex::gemini_http::post::PostRequest;
use betterlite_vertex::vertex_embedding_call::post::{ClientTimeout, PostError, Timeout};
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::client;
use crate::vertex_dispatch::gemini::{supplied_client, with_deadline};

const WORTH_WAITING: Duration = Duration::from_secs(10);

fn request<'request>(
    headers: &'request BTreeMap<String, SecretString>,
    timeout: ClientTimeout,
) -> PostRequest<'request> {
    PostRequest {
        url: "https://vertex.example/v1/models/gemini-2.5-flash:generateContent",
        headers,
        body: b"{}",
        timeout,
    }
}

// the deployment's client answers with the deployment's deadline, so a stalled upstream fails at timeout=1
#[tokio::test]
async fn a_supplied_deployment_transport_keeps_the_deployment_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the stall listens");
    let address = listener.local_addr().expect("the stall has an address");
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (_socket, _address) = listener.accept().await.expect("the call connects");
        pending::<()>().await;
    });
    let url = format!("http://{address}/vertex");
    let headers = BTreeMap::new();
    let supplied = supplied_client(&client(), Duration::from_secs(1));
    let started = Instant::now();
    let result = timeout(
        WORTH_WAITING,
        supplied.transport.post(PostRequest {
            url: &url,
            headers: &headers,
            body: b"{}",
            timeout: ClientTimeout::HandlerDefault,
        }),
    )
    .await
    .expect("the deployment timeout ends the call, not the client's own read timeout");
    let elapsed = started.elapsed();
    tasks.shutdown().await;
    assert!(matches!(result, Err(PostError::Timeout)));
    assert!(
        elapsed >= Duration::from_millis(900),
        "the call gave up after {elapsed:?}, before its one-second deadline"
    );
}

// an explicit deadline stays, and a zero timeout is LiteLLM's absent one, so the handler default stays
#[test]
fn only_a_positive_handler_default_takes_the_deployment_timeout() {
    let headers = BTreeMap::new();
    let explicit = ClientTimeout::Explicit(Timeout {
        total: Duration::from_secs(5),
        connect: Duration::from_secs(5),
    });
    let kept = with_deadline(request(&headers, explicit), Duration::from_secs(1));
    assert_eq!(kept.timeout, explicit);
    let zero = with_deadline(
        request(&headers, ClientTimeout::HandlerDefault),
        Duration::ZERO,
    );
    assert_eq!(zero.timeout, ClientTimeout::HandlerDefault);
    let taken = with_deadline(
        request(&headers, ClientTimeout::HandlerDefault),
        Duration::from_secs(1),
    );
    assert_eq!(
        taken.timeout,
        ClientTimeout::Explicit(Timeout {
            total: Duration::from_secs(1),
            connect: Duration::from_secs(1),
        })
    );
}
