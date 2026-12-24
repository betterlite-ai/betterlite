use std::collections::BTreeMap;
use std::io;
use std::slice;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_namespaces::records::{
    CacheWrite, FunctionRecord, ToolCallRecord,
};
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_models::decisions::Json;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::ports::CallerToolCalls;
use super::test_ports::KeyedToolCalls;
use super::{Embeddings, SEMANTIC, install, ports, runtime};

const BEDROCK_PASS: &str = r#"{"action":"NONE","usage":{"textUnits":1}}"#;

struct SeenKeys {
    inner: KeyedToolCalls,
    keys: Mutex<Vec<Option<String>>>,
}

impl CallerToolCalls for SeenKeys {
    fn for_key(&self, auth: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        let hashed = auth.and_then(|held| account_limits(held).hashed_api_key);
        self.keys.lock().unwrap().push(hashed.map(str::to_owned));
        self.inner.for_key(auth)
    }
}

struct BedrockServer {
    base: String,
    bodies: Arc<Mutex<Vec<String>>>,
    _server: JoinSet<io::Result<()>>,
}

fn key(secret: &str) -> UserAPIKeyAuth {
    let fields = BTreeMap::from([("api_key".to_owned(), JsonData::String(secret.to_owned()))]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn keyed_store() -> Arc<KeyedToolCalls> {
    Arc::new(KeyedToolCalls {
        store: ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap(),
    })
}

fn store_lookup_call(view: &DualLocalCache) {
    let write = CacheWrite {
        key: "call_1".to_owned(),
        value: ToolCallRecord {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionRecord {
                name: "lookup".to_owned(),
                arguments: Json::Text(r#"{"city":"Paris"}"#.to_owned()),
                status: None,
                provider_specific_fields: None,
            },
            provider_specific_fields: None,
        },
    };
    store_tool_calls(view, vec![write]);
}

fn tool_output_request() -> Object {
    serde_json::from_str(
        r#"{"model":"m","input":[{"type":"function_call_output","call_id":"call_1","output":"the tool output"}]}"#,
    )
    .unwrap()
}

fn roles(data: &Object) -> Vec<&str> {
    let Some(GuardrailValue::Array(messages)) = data.get("messages") else {
        panic!("the scan writes the messages back");
    };
    let mut found = Vec::new();
    for message in messages {
        let GuardrailValue::Object(fields) = message else {
            panic!("a message is an object");
        };
        let Some(GuardrailValue::Text(role)) = fields.get("role") else {
            panic!("a message has a role");
        };
        found.push(role.as_str());
    }
    found
}

async fn bedrock_server() -> BedrockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&bodies);
    let router = Router::new().fallback(move |body: String| {
        seen.lock().unwrap().push(body);
        async { (StatusCode::OK, BEDROCK_PASS) }
    });
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, router).into_future());
    BedrockServer {
        base: format!("http://{address}"),
        bodies,
        _server: server,
    }
}

async fn bedrock_over(port: Arc<KeyedToolCalls>, endpoint: &str) -> Arc<LiveGuardrail> {
    let mut settings = ports();
    settings.tool_calls = port;
    let (held, store) = runtime(settings);
    let params = format!(
        r#"{{"guardrail":"bedrock","mode":["pre_call","during_call"],"default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{endpoint}"}}"#
    );
    install(&held, "bedrock-view", &params).await;
    GuardrailClasses::new(held, store)
        .live("bedrock-view")
        .await
        .unwrap()
}

async fn semantic_over(port: Arc<SeenKeys>) -> Arc<LiveGuardrail> {
    let mut settings = ports();
    settings.tool_calls = port;
    let (held, store) = runtime(settings);
    install(&held, "routing", SEMANTIC).await;
    let classes = GuardrailClasses::new(held, store);
    classes
        .embedder()
        .set(Arc::new(Embeddings::default()))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    classes.live("routing").await.unwrap()
}

// the semantic guard scores only the last user message, so the view it is handed is what a test can see
#[tokio::test]
async fn tool_call_view_semantic_guard_reads_each_keys_own_view() {
    let spy = Arc::new(SeenKeys {
        inner: KeyedToolCalls {
            store: ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap(),
        },
        keys: Mutex::new(Vec::new()),
    });
    let live = semantic_over(Arc::clone(&spy)).await;
    let (key_a, key_b) = (key("sk-a"), key("sk-b"));
    let hashed_a = account_limits(&key_a).hashed_api_key.map(str::to_owned);
    let hashed_b = account_limits(&key_b).hashed_api_key.map(str::to_owned);
    assert_ne!(hashed_a, hashed_b);
    let mut data = tool_output_request();
    let outcome = live.pre_call(&key_a, &mut data, "aresponses").await;
    assert_eq!(outcome.unwrap(), PreCallOutcome::Unchanged);
    assert_eq!(
        spy.keys.lock().unwrap().as_slice(),
        slice::from_ref(&hashed_a)
    );
    live.pre_call(&key_b, &mut data, "aresponses")
        .await
        .unwrap();
    assert_eq!(*spy.keys.lock().unwrap(), [hashed_a, hashed_b]);
}

#[tokio::test]
async fn tool_call_view_bedrock_pre_call_replays_only_the_callers_own_call() {
    let port = keyed_store();
    let (key_a, key_b) = (key("sk-a"), key("sk-b"));
    store_lookup_call(&port.for_key(Some(&key_a)));
    let server = bedrock_server().await;
    let guardrail = bedrock_over(Arc::clone(&port), &server.base).await;
    let mut for_a = tool_output_request();
    guardrail
        .pre_call(&key_a, &mut for_a, "aresponses")
        .await
        .unwrap();
    assert_eq!(roles(&for_a), ["assistant", "tool"]);
    let mut for_b = tool_output_request();
    guardrail
        .pre_call(&key_b, &mut for_b, "aresponses")
        .await
        .unwrap();
    assert_eq!(roles(&for_b), ["tool"]);
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(bodies.iter().all(|body| body.contains("the tool output")));
}

#[tokio::test]
async fn tool_call_view_bedrock_moderation_without_a_key_reads_the_no_auth_view() {
    let port = keyed_store();
    store_lookup_call(&port.for_key(None));
    let server = bedrock_server().await;
    let guardrail = bedrock_over(Arc::clone(&port), &server.base).await;
    let mut keyless = tool_output_request();
    guardrail
        .moderation(None, &mut keyless, "aresponses")
        .await
        .unwrap();
    assert_eq!(roles(&keyless), ["assistant", "tool"]);
    let mut keyed = tool_output_request();
    guardrail
        .moderation(Some(&key("sk-a")), &mut keyed, "aresponses")
        .await
        .unwrap();
    assert_eq!(roles(&keyed), ["tool"]);
}
