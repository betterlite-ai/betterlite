use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension};
use axum::http::Request;
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_core::api::request_intake::settings::{IntakeClock, IntakeObserver};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::{ANSWER, FIXED_TIME, object};

pub(super) struct Fixture {
    pub(super) server: Arc<ServerState>,
    pub(super) recorder: Arc<Recorder>,
}

#[derive(Default)]
pub(super) struct Recorder {
    results: Mutex<Vec<RequestIntakeResult>>,
}

impl IntakeObserver for Recorder {
    fn record(&self, result: &RequestIntakeResult) {
        self.results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(result.clone());
    }
}

impl Recorder {
    pub(super) fn single(&self) -> RequestIntakeResult {
        let results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(results.len(), 1, "exactly one intake record");
        results.first().cloned().expect("the recorded intake")
    }
}

struct FixedClock(f64);

impl IntakeClock for FixedClock {
    fn now_seconds(&self) -> f64 {
        self.0
    }
}

fn source(base: &str, extra: &str) -> String {
    format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_base: '{base}', api_key: deployment-key, timeout: 30}}}}\n{extra}"
    )
}

pub(super) fn request_fixture(base: &str, extra: &str) -> Fixture {
    let config: Config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source(base, extra))
    .expect("the config loads");
    let executor =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(3)).expect("the executor");
    let shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    let server = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let recorder = Arc::new(Recorder::default());
    let recorder_clone = Arc::clone(&recorder);
    server.request_intake.set_observer(recorder_clone);
    server
        .request_intake
        .set_clock(Arc::new(FixedClock(FIXED_TIME)));
    Fixture { server, recorder }
}

pub(super) fn listener_fixture(listener: &TcpListener, extra: &str) -> Fixture {
    let base = format!(
        "http://{}/v1",
        listener.local_addr().expect("the bound address")
    );
    request_fixture(&base, extra)
}

pub(super) fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("key fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a key record")
}

pub(super) fn auth_for(key: UserAPIKeyAuth) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: String::new(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

pub(super) fn router(fixture: &Fixture, auth: &AuthContext, peer: Option<SocketAddr>) -> Router {
    let calls = ChatCalls::new(
        &fixture.server.config,
        Arc::clone(&fixture.server.executor),
        &fixture.server,
    )
    .expect("the chat calls");
    let mut router = chat_routes_with_call_id(Arc::new(calls), false)
        .expect("the chat routes")
        .layer(Extension(Arc::clone(&fixture.server)))
        .layer(Extension(auth.clone()));
    if let Some(socket_addr) = peer {
        router = router.layer(Extension(ConnectInfo(socket_addr)));
    }
    router
}

pub(super) fn post(path: &str, body: &Json, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::post(path)
        .header("host", "proxy.local")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let encoded = serde_json::to_vec(body).expect("the body serializes");
    builder.body(Body::from(encoded)).expect("the request")
}

pub(super) struct Upstream {
    pub(super) head: String,
    pub(super) body: IndexMap<String, Json>,
}

pub(super) async fn upstream(listener: &TcpListener) -> Option<Upstream> {
    let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(2), listener.accept()).await else {
        return None;
    };
    let mut head_bytes = Vec::new();
    while !head_bytes.ends_with(b"\r\n\r\n") {
        head_bytes.push(stream.read_u8().await.ok()?);
    }
    let head_text = String::from_utf8(head_bytes).expect("the request head is UTF-8");
    let length = head_text
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(str::to_owned)
        })
        .and_then(|text| text.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.ok()?;
    let decoded = object(serde_json::from_slice(&body).expect("the provider body is JSON"));
    let (content_type, answer) = if decoded.get("stream") == Some(&Json::Bool(true)) {
        ("text/event-stream", STREAM_ANSWER)
    } else {
        ("application/json", ANSWER)
    };
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\r\n{answer}",
        answer.len()
    );
    stream.write_all(reply.as_bytes()).await.ok()?;
    Some(Upstream {
        head: head_text,
        body: decoded,
    })
}

pub(super) async fn exchange(
    fixture: &Fixture,
    listener: TcpListener,
    auth: &AuthContext,
    request: Request<Body>,
    peer: Option<SocketAddr>,
) -> (Option<Upstream>, Response) {
    let answered = router(fixture, auth, peer).oneshot(request);
    let (sent, response) = tokio::join!(upstream(&listener), answered);
    (sent, response.expect("the route answers"))
}

const STREAM_ANSWER: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
