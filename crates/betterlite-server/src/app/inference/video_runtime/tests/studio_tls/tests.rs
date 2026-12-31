#![cfg(test)]

use crate::api::video_content_remix_routes::tests::captured;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use rcgen::generate_simple_self_signed;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt as _;

use super::{Deployment, boot, config, video_router};
use crate::app::inference::video_runtime::studio::client;
use crate::routes::tests::state_for;
use betterlite_http::proxy::pool::ClientPool;
use rstest::rstest;

#[rstest]
#[case::configured(Some(false), 0)]
#[case::updated(Some(true), 1)]
#[case::default(None, 0)]
#[test]
fn studio_pool(#[case] verify: Option<bool>, #[case] created: usize) {
    let mut source = config("https://localhost", Deployment::Studio, "");
    source
        .model_list
        .first_mut()
        .unwrap()
        .litellm_params
        .ssl_verify = Some(false);
    let server = state_for(&source);
    let pool = ClientPool::new(2, server.shared.http.limits);
    let _first = client(&server, &pool, verify).unwrap();
    let _second = client(&server, &pool, verify).unwrap();
    assert_eq!(pool.client_count(), created);
}

const PENDING: &str = r#"{"name":"operations/scene1","done":false}"#;

async fn accept(listener: TcpListener, body: &'static str) -> bool {
    let identity = generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let (socket, _peer) = listener.accept().await.unwrap();
    let Ok(stream) = TlsAcceptor::from(Arc::new(tls)).accept(socket).await else {
        return false;
    };
    let provider: Router = Router::new().fallback(move |_body: String| async move {
        ([("content-type", "application/json")], body)
    });
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().keep_alive(false);
    builder
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(provider))
        .await
        .unwrap();
    true
}

pub(super) async fn tls_request(verify: bool, initial: Option<bool>) -> Response {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let mut source = config(&base, Deployment::Studio, "");
    source
        .model_list
        .first_mut()
        .unwrap()
        .litellm_params
        .ssl_verify = Some(verify);
    let mut startup = config(&base, Deployment::Studio, "");
    startup
        .model_list
        .first_mut()
        .unwrap()
        .litellm_params
        .ssl_verify = initial;
    let (app, state) = boot(&startup).await;
    if initial != Some(verify) {
        let handle = state.shared.router.get().unwrap();
        *handle.catalog.write().unwrap() = video_router(&source).catalog_snapshot();
    }
    let call = Request::post("/videos")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"studio","prompt":"sky"}"#))
        .unwrap();
    let (handshake, response) = tokio::join!(
        timeout(Duration::from_secs(10), accept(listener, PENDING)),
        app.oneshot(call)
    );
    assert_eq!(handshake.unwrap(), !verify);
    response.unwrap()
}

async fn fetch_content(base: &str, listener: TcpListener, body: &'static str) -> (bool, Response) {
    let mut source = config(base, Deployment::Studio, "");
    source
        .model_list
        .first_mut()
        .unwrap()
        .litellm_params
        .ssl_verify = Some(false);
    let (app, _state) = boot(&source).await;
    let id = encode_video_id_with_provider(
        "operations/scene1",
        "gemini",
        Some("veo-3.1-generate-preview"),
    );
    let call = Request::get(format!("/videos/{id}/content"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let (handshake, response) = tokio::join!(
        timeout(Duration::from_secs(10), accept(listener, body)),
        app.oneshot(call)
    );
    (handshake.unwrap(), response.unwrap())
}

pub(super) async fn content_tls(artifact: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    if !artifact {
        let (accepted, response) = fetch_content(&base, listener, PENDING).await;
        assert!(!accepted);
        assert!(response.status().is_server_error());
        return;
    }
    let body = format!(
        r#"{{"name":"operations/scene1","done":true,"response":{{"generateVideoResponse":{{"generatedSamples":[{{"video":{{"uri":"{base}/scene.mp4"}}}}]}}}}}}"#
    );
    let operation = serve(
        reply("200 OK", &[("content-type", "application/json")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let origin = format!("http://{}", operation.address);
    let (accepted, response) = fetch_content(&origin, listener, "movie").await;
    assert!(accepted);
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(bytes.as_ref(), b"movie");
    let sent = captured(operation).await.unwrap();
    assert_eq!(sent.line, "GET /v1beta/operations/scene1 HTTP/1.1");
}
