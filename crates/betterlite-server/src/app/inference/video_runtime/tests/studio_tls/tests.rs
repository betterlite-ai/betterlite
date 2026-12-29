#![cfg(test)]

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

async fn accept(listener: TcpListener) -> bool {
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
    let provider: Router = Router::new().fallback(|_body: String| async {
        (
            [("content-type", "application/json")],
            r#"{"name":"operations/scene1","done":false}"#,
        )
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
        timeout(Duration::from_secs(10), accept(listener)),
        app.oneshot(call)
    );
    assert_eq!(handshake.unwrap(), !verify);
    response.unwrap()
}
