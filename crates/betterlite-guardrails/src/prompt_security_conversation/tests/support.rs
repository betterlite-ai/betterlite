#![cfg(test)]

use std::collections::BTreeMap;
use std::future::IntoFuture as _;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use reqwest::Client;
use serde_json::from_str;
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use tokio::task::JoinSet;

use super::initialize::{PromptSecurityArgs, initialize_prompt_security};
use super::{Options, PromptSecurity, Slots};
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::GuardrailApiInputs;
use crate::guardrail_message_scope::Object;

pub(super) fn args() -> PromptSecurityArgs {
    let params =
        decode_litellm_params(br#"{"guardrail":"prompt_security","mode":"pre_call"}"#).unwrap();
    initialize_prompt_security(&params, Some("guard")).unwrap()
}

pub(super) fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "PROMPT_SECURITY_API_BASE".to_owned(),
            "https://guard.example".to_owned(),
        ),
        (
            "PROMPT_SECURITY_API_KEY".to_owned(),
            "sample-key".to_owned(),
        ),
    ])
}

// Only the server crate can link the complete translation helpers.
pub(super) const SLOTS: Slots = Slots {
    read: |message| match message.get("content") {
        Some(GuardrailValue::Text(text)) => vec![text],
        Some(GuardrailValue::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                let GuardrailValue::Object(fields) = part else {
                    return None;
                };
                let GuardrailValue::Text(text) = fields.get("text")? else {
                    return None;
                };
                Some(text.as_str())
            })
            .collect(),
        _ => Vec::new(),
    },
    replace: |message, texts| {
        let [text] = texts else { return None };
        let mut output = message.clone();
        output.insert("content".to_owned(), GuardrailValue::Text(text.clone()));
        Some(output)
    },
};

pub(super) fn guard() -> PromptSecurity {
    PromptSecurity::new(
        &args(),
        Options::default(),
        &environment(),
        Client::default(),
        SLOTS,
    )
    .unwrap()
}

pub(super) struct Call {
    pub(super) headers: HeaderMap,
    pub(super) payload: Object,
}

pub(super) struct Vendor {
    pub(super) reply: String,
    pub(super) choices: BTreeMap<&'static str, &'static str>,
    pub(super) poll: &'static str,
    pub(super) status: StatusCode,
}

struct Server {
    barrier: Barrier,
    vendor: Vendor,
    calls: Arc<Mutex<Vec<Call>>>,
    files: Arc<Mutex<Vec<HeaderMap>>>,
}

pub(super) struct Fixture {
    pub(super) guard: PromptSecurity,
    pub(super) calls: Arc<Mutex<Vec<Call>>>,
    pub(super) files: Arc<Mutex<Vec<HeaderMap>>>,
    _server: JoinSet<io::Result<()>>,
}

impl Vendor {
    pub(super) async fn start(self) -> Fixture {
        let state = Arc::new(Server {
            barrier: Barrier::new(self.choices.len().max(1)),
            vendor: self,
            calls: Arc::default(),
            files: Arc::default(),
        });
        let app = Router::new()
            .route("/api/protect", post(protect))
            .route("/api/sanitizeFile", post(upload).get(poll))
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = args();
        config.api_base = Some(format!("http://{}", listener.local_addr().unwrap()));
        config.timeout = Some(5.0_f64);
        let mut server = JoinSet::new();
        server.spawn(axum::serve(listener, app).into_future());
        let mut guard = PromptSecurity::new(
            &config,
            Options::default(),
            &environment(),
            Client::default(),
            SLOTS,
        )
        .unwrap();
        guard.files.settings.poll_interval = Duration::ZERO;
        Fixture {
            guard,
            calls: Arc::clone(&state.calls),
            files: Arc::clone(&state.files),
            _server: server,
        }
    }
}

async fn protect(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    let payload: Object = from_str(&body).unwrap();
    let reply: &str = match payload.get("response") {
        Some(GuardrailValue::Text(text)) => state
            .vendor
            .choices
            .get(text.as_str())
            .copied()
            .unwrap_or(state.vendor.reply.as_str()),
        _ => &state.vendor.reply,
    };
    state.calls.lock().unwrap().push(Call { headers, payload });
    state.barrier.wait().await;
    (state.vendor.status, reply.to_owned())
}

async fn upload(State(state): State<Arc<Server>>, headers: HeaderMap) -> &'static str {
    state.files.lock().unwrap().push(headers);
    r#"{"jobId":"test"}"#
}

async fn poll(State(state): State<Arc<Server>>, headers: HeaderMap) -> &'static str {
    state.files.lock().unwrap().push(headers);
    state.vendor.poll
}

pub(super) async fn fixture(reply: &str) -> Fixture {
    let vendor = Vendor {
        reply: reply.to_owned(),
        choices: BTreeMap::new(),
        poll: "",
        status: StatusCode::OK,
    };
    vendor.start().await
}

impl Fixture {
    pub(super) async fn scan(
        &self,
        side: GuardrailInputType,
        input: &str,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        self.guard
            .apply_guardrail(from_str(input).unwrap(), &mut Object::new(), side, None)
            .await
    }
}
