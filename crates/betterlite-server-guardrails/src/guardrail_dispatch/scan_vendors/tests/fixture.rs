use std::future::IntoFuture as _;
use std::io;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::super::super::ports::ClassPorts;
use super::{GuardrailClasses, LiveGuardrail, api_inputs, install, ports, runtime};

pub(super) struct Seen {
    pub(super) authority: Option<String>,
    pub(super) authorization: Option<String>,
    pub(super) body: String,
}

pub(super) struct Fixture {
    pub(super) base: String,
    pub(super) seen: Arc<Mutex<Vec<Seen>>>,
    _server: JoinSet<io::Result<()>>,
}

impl Fixture {
    pub(super) fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

pub(super) async fn serve(status: u16, reply: &str) -> Fixture {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let canned = reply.to_owned();
    let code = StatusCode::from_u16(status).unwrap();
    let answer = move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let captured = Arc::clone(&recorded);
        let text = canned.clone();
        async move {
            captured.lock().unwrap().push(Seen {
                authority: uri.authority().map(ToString::to_string),
                authorization: headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
                body: String::from_utf8_lossy(&body).into_owned(),
            });
            (code, [("content-type", "application/json")], text)
        }
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, Router::new().fallback(answer)).into_future());
    Fixture {
        base,
        seen,
        _server: server,
    }
}

pub(super) async fn apply_once(
    settings: ClassPorts,
    params: &str,
    fixture: &Fixture,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let (held, store) = runtime(settings);
    install(&held, "scan-reply", &params.replace("BASE", &fixture.base)).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("scan-reply").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("{params} did not build as a vendor hook");
    };
    let inputs = api_inputs(
        Some(vec!["scan me".to_owned()]),
        None,
        Some("gpt-4o".to_owned()),
    );
    hook.apply_guardrail(
        inputs,
        &mut Object::default(),
        GuardrailInputType::Request,
        None,
    )
    .await
}

pub(super) async fn apply_default(
    params: &str,
    status: u16,
    reply: &str,
) -> (Result<GuardrailApiInputs, GuardrailFailure>, usize) {
    let fixture = serve(status, reply).await;
    let outcome = apply_once(ports(), params, &fixture).await;
    (outcome, fixture.requests())
}
