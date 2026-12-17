use std::io;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Uri};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

#[derive(Clone)]
pub(super) struct Seen {
    pub(super) path: String,
    pub(super) headers: HeaderMap,
    pub(super) body: GuardrailValue,
}

impl Seen {
    pub(super) fn field(&self, name: &str) -> GuardrailValue {
        let GuardrailValue::Object(fields) = &self.body else {
            panic!("the request body is not a JSON object");
        };
        fields.get(name).cloned().unwrap_or(GuardrailValue::Null)
    }
}

type Requests = Arc<Mutex<Vec<Seen>>>;

async fn answer(
    State((reply, requests)): State<(&'static str, Requests)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ([(&'static str, &'static str); 1], &'static str) {
    requests.lock().unwrap().push(Seen {
        path: uri.path().to_owned(),
        headers,
        body: serde_json::from_slice(&body).unwrap_or(GuardrailValue::Null),
    });
    ([("content-type", "application/json")], reply)
}

pub(super) struct Fixture {
    pub(super) base: String,
    requests: Requests,
    _server: JoinSet<io::Result<()>>,
}

impl Fixture {
    pub(super) async fn serve(reply: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Requests::default();
        let app = Router::new()
            .fallback(answer)
            .with_state((reply, Arc::clone(&requests)));
        let mut server = JoinSet::new();
        server.spawn(axum::serve(listener, app).into_future());
        Self {
            base,
            requests,
            _server: server,
        }
    }

    pub(super) fn first(&self) -> Seen {
        let requests = self.requests.lock().unwrap();
        requests.first().cloned().unwrap()
    }
}
