#![cfg(test)]

use super::super::tests::{install, runtime, test_ports::ports};
use super::super::{classes::GuardrailClasses, live::LiveGuardrail};
use crate::guardrails::callback_caps::traits::HookOverrides;
use axum::Router;
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_message_scope::Object;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

mod bedrock_hooks;
mod bedrock_live;
mod convert_helpers;
mod lakera_hooks;
mod lakera_secrets;
mod stream_hooks;

const BEDROCK_BLOCK_RESPONSE: &str = r#"{"action":"GUARDRAIL_INTERVENED","outputs":[{"text":"blocked text"}],"assessments":[{"topicPolicy":{"topics":[{"name":"denied","type":"DENY","action":"BLOCKED"}]}}],"usage":{"textUnits":7}}"#;
const BEDROCK_AWS: &str = r#""guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY""#;

async fn live(id: &str, params: &str) -> Arc<LiveGuardrail> {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    GuardrailClasses::new(held, store).live(id).await.unwrap()
}

fn assert_vendor(live: &LiveGuardrail, class_name: &str, expected: HookOverrides) {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    assert_eq!(hook.class_name(), class_name);
    assert_eq!(live.overrides(), expected);
}

fn bedrock_json(mode: &str, extra: &str, endpoint: &str) -> String {
    format!(
        r#"{{"guardrail":"bedrock","mode":"{mode}",{extra}{BEDROCK_AWS},"aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{endpoint}"}}"#
    )
}

async fn bedrock_guardrail(
    id: &str,
    mode: &str,
    extra: &str,
    response: &'static str,
) -> (Arc<LiveGuardrail>, LakeraServer) {
    let server = fixture_server(response).await;
    let guardrail = live(id, &bedrock_json(mode, extra, &server.base)).await;
    (guardrail, server)
}

struct LakeraServer {
    base: String,
    requests: Arc<AtomicUsize>,
    authorizations: Arc<Mutex<Vec<String>>>,
    _server: JoinSet<io::Result<()>>,
}

impl LakeraServer {
    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn authorizations(&self) -> Vec<String> {
        self.authorizations.lock().unwrap().clone()
    }
}

async fn fixture_server(response: &'static str) -> LakeraServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    let authorizations = Arc::new(Mutex::new(Vec::new()));
    let signed = Arc::clone(&authorizations);
    let router = Router::new().fallback(move |headers: HeaderMap| {
        seen.fetch_add(1, Ordering::SeqCst);
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        signed.lock().unwrap().push(authorization);
        async move { (StatusCode::OK, response) }
    });
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, router).into_future());
    LakeraServer {
        base: format!("http://{address}"),
        requests,
        authorizations,
        _server: server,
    }
}

fn prompt_request(content: &str) -> Object {
    let message = BTreeMap::from([
        ("role".to_owned(), GuardrailValue::Text("user".to_owned())),
        (
            "content".to_owned(),
            GuardrailValue::Text(content.to_owned()),
        ),
    ]);
    BTreeMap::from([(
        "messages".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(message)]),
    )])
}

fn first_message_content(data: &Object) -> Option<&GuardrailValue> {
    let GuardrailValue::Array(messages) = &data["messages"] else {
        panic!("the request messages remain an array");
    };
    let Some(GuardrailValue::Object(message)) = messages.first() else {
        panic!("the request message remains an object");
    };
    message.get("content")
}

fn applied_guardrails(data: &Object) -> Option<&GuardrailValue> {
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        panic!("the scan records its applied guardrail in request metadata");
    };
    metadata.get("applied_guardrails")
}

fn choice_content(response: &GuardrailValue) -> Option<&GuardrailValue> {
    let GuardrailValue::Object(fields) = response else {
        panic!("the response is a JSON object");
    };
    let Some(GuardrailValue::Array(choices)) = fields.get("choices") else {
        panic!("the response has choices");
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        panic!("the response has a choice");
    };
    let Some(GuardrailValue::Object(message)) = choice.get("message") else {
        panic!("the choice has a message");
    };
    message.get("content")
}
