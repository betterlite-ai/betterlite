#![cfg(test)]

use std::collections::BTreeMap;
use std::future::IntoFuture as _;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::http::header::LOCATION;
use axum::routing::{get, post};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use indexmap::IndexMap;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;

use super::UserUrlTransport;
use crate::primitives::http::transport::{
    HttpMethod, OutboundHttp as _, OutboundRequest, RequestBody, TransportFailure,
};
use crate::primitives::http::{HttpRequest, http_request};
use crate::primitives::json_value::JsonValue;

struct Server {
    base: String,
    landed: Arc<AtomicUsize>,
    _tasks: JoinSet<io::Result<()>>,
}

async fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let landed = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&landed);
    let router = Router::new()
        .route(
            "/ok",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { "fine" }
            }),
        )
        .route(
            "/redirect",
            post(|| async { (StatusCode::FOUND, [(LOCATION, "/ok")]) })
                .get(|| async { (StatusCode::FOUND, [(LOCATION, "/ok")]) }),
        )
        .route(
            "/slow",
            get(|| async {
                sleep(Duration::from_secs(5)).await;
                "late"
            })
            .post(|| async {
                sleep(Duration::from_secs(5)).await;
                "late"
            }),
        );
    let mut tasks = JoinSet::new();
    tasks.spawn(axum::serve(listener, router).into_future());
    Server {
        base,
        landed,
        _tasks: tasks,
    }
}

fn transport(validation: bool, allowed_hosts: &[String]) -> UserUrlTransport {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    UserUrlTransport {
        fetcher: UserUrlFetcher {
            validator: UrlValidator::new(SystemResolver, allowed_hosts, &Verification::Enabled),
            validation,
        },
        client: ProxiedClient::outbound(&policy).unwrap(),
    }
}

fn request(method: &str, url: String) -> HttpRequest {
    HttpRequest {
        url,
        method: method.to_owned(),
        headers: IndexMap::new(),
        body: JsonValue::Null,
        timeout: None,
    }
}

fn outbound(method: HttpMethod, url: String, timeout: Duration) -> OutboundRequest {
    OutboundRequest {
        method,
        url,
        headers: Vec::new(),
        body: RequestBody::Empty,
        timeout,
        connect_timeout: Duration::from_secs(5),
        follow_redirects: true,
    }
}

#[tokio::test]
async fn transport_validation_refuses_a_private_address_with_the_policy_on() {
    let server = serve().await;
    let url = format!("{}/ok", server.base);
    let refused = transport(true, &[]);
    assert!(refused.user_url_validation());
    let Err(TransportFailure::Refused { message }) = refused.validate_url(&url).await else {
        panic!("a loopback address passed validation");
    };
    assert!(
        message.starts_with("URL targets a blocked address (127.0.0.1)"),
        "{message}"
    );
    let result = http_request(&refused, request("GET", url)).await;
    assert_eq!(result.status_code, 0);
    assert!(!result.success);
    assert_eq!(
        result.error.as_deref(),
        Some(
            "Blocked URL: URL targets a blocked address (127.0.0.1). If this is a legitimate internal service, add the host to `user_url_allowed_hosts` in litellm_settings."
        )
    );
    assert_eq!(server.landed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn transport_validation_lets_a_private_address_through_with_the_policy_off() {
    let server = serve().await;
    let open = transport(false, &[]);
    assert!(!open.user_url_validation());
    let result = http_request(&open, request("GET", format!("{}/ok", server.base))).await;
    assert_eq!(result.error, None);
    assert_eq!(result.status_code, 200);
    assert_eq!(result.body, JsonValue::String("fine".to_owned()));
    assert_eq!(server.landed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transport_validation_pins_an_allowlisted_host() {
    let server = serve().await;
    let allowed = transport(true, &["127.0.0.1".to_owned()]);
    let port = server.base.rsplit(':').next().unwrap();
    let destination = allowed
        .validate_url(&format!("{}/ok", server.base))
        .await
        .unwrap();
    assert_eq!(destination.url, format!("{}/ok", server.base));
    assert_eq!(destination.host_header, format!("127.0.0.1:{port}"));
}

#[rstest]
#[case::validating_post(true, "POST", 302, 0)]
#[case::unvalidated_post(false, "POST", 200, 1)]
#[case::validating_get_checks_each_hop(true, "GET", 200, 1)]
#[tokio::test]
async fn transport_redirects_are_not_followed_while_validating(
    #[case] validation: bool,
    #[case] method: &str,
    #[case] status: u16,
    #[case] landed: usize,
) {
    let server = serve().await;
    let client = transport(validation, &["127.0.0.1".to_owned()]);
    let result = http_request(
        &client,
        request(method, format!("{}/redirect", server.base)),
    )
    .await;
    assert_eq!(result.error, None);
    assert_eq!(result.status_code, status);
    assert_eq!(server.landed.load(Ordering::SeqCst), landed);
}

#[rstest]
#[case::get(HttpMethod::Get)]
#[case::post(HttpMethod::Post)]
#[tokio::test]
async fn transport_timeout_maps_to_timed_out(#[case] method: HttpMethod) {
    let server = serve().await;
    let client = transport(false, &[]);
    let slow = outbound(
        method,
        format!("{}/slow", server.base),
        Duration::from_millis(100),
    );
    let outcome = if method == HttpMethod::Get {
        client.safe_get(slow).await
    } else {
        client.send(slow).await
    };
    assert_eq!(outcome, Err(TransportFailure::TimedOut));
}

#[tokio::test]
async fn transport_send_carries_the_body_and_reports_other_failures() {
    let client = transport(false, &[]);
    let mut unparsable = outbound(
        HttpMethod::Post,
        "not a url".to_owned(),
        Duration::from_secs(1),
    );
    unparsable.body = RequestBody::Text("hello".to_owned());
    let Err(TransportFailure::Failed { message }) = client.send(unparsable).await else {
        panic!("an unparsable URL was sent");
    };
    assert_eq!(message, "relative URL without a base");
    let mut bad_header = outbound(
        HttpMethod::Get,
        "http://127.0.0.1:1/".to_owned(),
        Duration::from_secs(1),
    );
    bad_header
        .headers
        .push(("bad header".to_owned(), "x".to_owned()));
    assert!(matches!(
        client.safe_get(bad_header).await,
        Err(TransportFailure::Failed { .. })
    ));
}
