use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::join;
use opentelemetry::{Context, context::FutureExt as _};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{ANSWER, CONFIG, answering, boot, key, logging_state, register, spec, stop};
use crate::app::inference::prompt_runtime::{PromptRuntime, pre_call};
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::PreCallHookError;
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::{AlertHooks, PreCallMode};
use crate::pre_call_step::step::HookLog;
use crate::proxy_logging::ports::PreCall;
use crate::proxy_logging::stream_guardrails::stream_parts;
use crate::state::ServerState;

#[derive(Default)]
struct Tracking(Mutex<Vec<Option<JsonMap>>>);

impl AlertHooks for Tracking {
    fn start_hanging_request_check(&self, data: Option<JsonMap>) {
        self.0.lock().unwrap().push(data);
    }
}

fn monitored(state: &ServerState, alerts: &Arc<Tracking>) -> PreCallHook {
    let parts = stream_parts(&state.shared.proxy_logging).unwrap();
    let hook = PreCallHook::new(
        Arc::<PipelineExecution>::clone(&parts.pipelines),
        Arc::clone(&parts.pipelines.hooks),
        Arc::<Tracking>::clone(alerts),
        None,
        Arc::new(CallbackCache::default()),
    );
    hook.set_prompt_templates(Arc::<PromptRuntime>::clone(PromptRuntime::for_server(
        state,
    )));
    hook
}

async fn delayed_backend(listener: &TcpListener, alerts: &Tracking) {
    let (connection, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(connection);
    let mut line = String::new();
    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
    assert!(line.starts_with("GET /beta/litellm_prompt_management?"));
    let calls = alerts.0.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let original = calls[0].as_ref().unwrap();
    assert_eq!(original["litellm_call_id"], "pending");
    assert_eq!(original["prompt_id"], "outer");
    reader
        .get_mut()
        .write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
}

async fn run_monitored(
    state: &ServerState,
    alerts: &Arc<Tracking>,
    mode: PreCallMode,
) -> Result<Option<JsonMap>, PreCallHookError> {
    let hook = monitored(state, alerts);
    let log = HookLog::default();
    *log.0.lock().unwrap() = Some(logging_state());
    let caller = key("{}");
    let call = PreCall {
        key: &caller,
        data: Some(serde_json::from_str(r#"{"model":"limited-chat","messages":[],"litellm_call_id":"pending","prompt_id":"outer"}"#).unwrap()),
        endpoint_type: EndpointType::Generic,
        call_type: HookCallType::Known(CallType::Acompletion),
        callbacks: &[],
    };
    let result = pre_call::run(&hook, call, mode)
        .with_context(Context::current_with_value(log.clone()))
        .await;
    assert!(log.0.lock().unwrap().is_some());
    result
}

#[tokio::test]
async fn logged_guardrails_only_skips_prompt_and_monitoring() {
    let proxy = boot(CONFIG, &[], key("{}"), answering(ANSWER)).await;
    register(&proxy.state, &spec("outer", "dotprompt", "Hello", 1)).await;
    let alerts = Arc::new(Tracking::default());
    let returned = run_monitored(&proxy.state, &alerts, PreCallMode::GuardrailsOnly)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(returned["prompt_id"], "outer");
    assert!(alerts.0.lock().unwrap().is_empty());
    stop(&proxy).await;
}

#[tokio::test]
async fn hanging_check_includes_a_pending_registry_fetch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let proxy = boot(CONFIG, &[], key("{}"), answering(ANSWER)).await;
    let prompt = serde_json::from_str(&format!(r#"{{"prompt_id":"outer","litellm_params":{{"prompt_id":"remote","prompt_integration":"generic_prompt_management","api_base":"http://{address}","api_key":"repository"}}}}"#)).unwrap();
    register(&proxy.state, &prompt).await;
    let alerts = Arc::new(Tracking::default());
    let fetch = run_monitored(&proxy.state, &alerts, PreCallMode::Full);
    let ((), result) = timeout(
        Duration::from_secs(5),
        join(delayed_backend(&listener, &alerts), fetch),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(PreCallHookError::Prompt(_))));
    assert_eq!(alerts.0.lock().unwrap().len(), 1);
    stop(&proxy).await;
}
