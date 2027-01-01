use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use futures_util::stream::unfold;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rcgen::generate_simple_self_signed;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

// Keep the URL seen by the provider collectors, including the fixed Vertex and AWS hosts.
const HOSTS: [&str; 6] = [
    "api.openai.com",
    "api.anthropic.com",
    "generativelanguage.googleapis.com",
    "us-central1-aiplatform.googleapis.com",
    "transcribe.us-east-1.amazonaws.com",
    "cost.test",
];

fn tls() -> (TlsAcceptor, ClientConfig) {
    let identity = generate_simple_self_signed(HOSTS.map(str::to_owned).to_vec()).unwrap();
    let cert = identity.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let server = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], PrivateKeyDer::from(key))
        .unwrap();
    let client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (TlsAcceptor::from(Arc::new(server)), client)
}

#[derive(Debug)]
pub(super) struct Received {
    pub(super) host: String,
    pub(super) path: String,
    pub(super) target: Option<String>,
    pub(super) body: Bytes,
}

#[derive(Clone)]
struct Script {
    replies: Arc<Mutex<VecDeque<Response>>>,
    requests: Sender<Received>,
}

impl Script {
    async fn respond(&self, request: Request<Incoming>) -> Response {
        let (parts, body) = request.into_parts();
        let received = Received {
            host: parts
                .headers
                .get(header::HOST)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
            path: parts.uri.path().to_owned(),
            target: parts
                .headers
                .get("x-amz-target")
                .map(|value| value.to_str().unwrap().to_owned()),
            body: to_bytes(Body::new(body), 65_536).await.unwrap(),
        };
        self.requests.try_send(received).unwrap();
        self.replies.lock().unwrap().pop_front().unwrap()
    }

    async fn serve(self, listener: TcpListener, acceptor: TlsAcceptor) {
        let mut connections = JoinSet::new();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let handshake = acceptor.accept(socket);
            let script = self.clone();
            connections.spawn(async move {
                let io = TokioIo::new(handshake.await.unwrap());
                let service = service_fn(move |request| {
                    let instance = script.clone();
                    async move { Ok::<_, Infallible>(instance.respond(request).await) }
                });
                // Dropping a streaming response can close the connection mid-write.
                let _result = http1::Builder::new().serve_connection(io, service).await;
            });
        }
    }
}

pub(super) struct Upstream {
    serving: JoinSet<()>,
    replies: Arc<Mutex<VecDeque<Response>>>,
    pub(super) requests: Receiver<Received>,
}

impl Upstream {
    pub(super) async fn start(client: &mut ProxiedClient) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (acceptor, config) = tls();
        let builder = base_builder().no_proxy().tls_backend_preconfigured(config);
        client.client = HOSTS
            .into_iter()
            .fold(builder, |current, host| current.resolve(host, address))
            .build()
            .unwrap();
        let (sender, requests) = mpsc::channel(4);
        let script = Script {
            replies: Arc::default(),
            requests: sender,
        };
        let replies = Arc::clone(&script.replies);
        let mut serving = JoinSet::new();
        serving.spawn(script.serve(listener, acceptor));
        Self {
            serving,
            replies,
            requests,
        }
    }

    pub(super) fn reply(&self, status: StatusCode, mime: &str, body: Body) {
        let response = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, mime)
            .body(body)
            .unwrap();
        self.replies.lock().unwrap().push_back(response);
    }

    pub(super) fn delayed(&self, mime: &str) -> Sender<&'static str> {
        let (sender, receiver) = mpsc::channel(4);
        let chunks = unfold(receiver, |mut input| async move {
            let text = input.recv().await?;
            Some((Ok::<_, Infallible>(text), input))
        });
        self.reply(StatusCode::OK, mime, Body::from_stream(chunks));
        sender
    }

    pub(super) async fn finish(&mut self) {
        self.serving.shutdown().await;
        assert!(self.requests.is_empty());
        assert!(self.replies.lock().unwrap().is_empty());
    }
}
