#![cfg(test)]
use super::*;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_config::{loader::ConfigLoader, proxy::ProxyPolicy, types::ProxyTrust};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::CallResult;
use betterlite_core::routes::CallType;
use betterlite_core::xai_mistral::dispatch::{self, Action};
use betterlite_core::xai_mistral::native::Reply;
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

use crate::xai_mistral::contract::XaiMistralRuntime;

const MODEL_ID: &str = "dep-1";

fn target(model: &str) -> Deployment {
    let mut deployment = listed(model);
    deployment.model_id = Some(MODEL_ID.to_owned());
    deployment
}

fn gateway(model: &str, api_base: &str) -> Dispatch {
    let listed = ModelDeployment {
        model_name: String::from("alias"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(model.to_owned()),
            api_base: Some(api_base.to_owned()),
            api_key: Some(SecretString::from("configured-key")),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    let mut deployment =
        ChatDeployment::resolve(&listed, &OpenAiDefaults::default()).expect("deployment");
    MODEL_ID.clone_into(&mut deployment.model_id);
    deployment.timeout = Duration::from_secs(8);
    Dispatch::new(
        vec![deployment],
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    )
}

fn runtime() -> XaiMistralRuntime {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    XaiMistralRuntime {
        config,
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        limits: WireDecodeLimits {
            max_json_bytes: 1024,
            max_items: 128,
            max_event_bytes: 64,
        },
    }
}

fn context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    })
}

async fn native(action: Action, model: &str, api_base: &str) -> XaiMistralResult {
    let deployment = target(model);
    let request = OperationRequest::XaiMistral(XaiMistralRequest::Native(Box::new(action)));
    let prepared = XaiMistral
        .prepare(&request, &deployment, &catalog())
        .unwrap();
    let PreparedRequest::XaiMistral(plan) = &prepared else {
        panic!("wrong prepared request")
    };
    let operation = plan
        .native_operation(
            "call",
            &deployment,
            runtime(),
            Some(XaiRealtimeNormalizer::default()),
        )
        .expect("the native plan is not a dispatcher operation");
    let CallResult::XaiMistralNative(result) = gateway(model, api_base)
        .execute(operation, &context())
        .await
        .unwrap()
    else {
        panic!("wrong result")
    };
    XaiMistralResult::Native(Box::new(result))
}

#[tokio::test]
async fn native_files_execute_through_the_dispatcher() {
    let server = serve(
        reply("200 OK", &[], r#"{"data":[{"id":"f"}]}"#),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}/v1", server.address);
    let answer = native(Action::ReadCollection, "xai/up", &base).await;
    let XaiMistralResult::Native(result) = answer else {
        panic!("wrong result")
    };
    let dispatch::Result::Files(response) = *result else {
        panic!("wrong native reply")
    };
    let Reply::List(records) = response.body else {
        panic!("wrong file reply")
    };
    assert_eq!(records.first().unwrap().id, "f");
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("GET /v1/files "), "{}", sent.line);
}

#[tokio::test]
async fn native_batches_execute_through_the_dispatcher() {
    let wire = r#"{"id":"j","created_at":1,"endpoint":"/v1/chat/completions","status":"QUEUED"}"#;
    let server = serve(reply("200 OK", &[], wire), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", server.address);
    let answer = native(
        Action::RetrieveBatch(String::from("j")),
        "mistral/up",
        &base,
    )
    .await;
    let XaiMistralResult::Native(result) = answer else {
        panic!("wrong result")
    };
    let dispatch::Result::Files(response) = *result else {
        panic!("wrong native reply")
    };
    let Reply::Batch(job) = response.body else {
        panic!("wrong batch reply")
    };
    assert_eq!(job.id, "j");
    let sent = server.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1/batch/jobs/j "),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn native_ocr_executes_through_the_dispatcher() {
    let answer = native(
        Action::Ocr(CallType::Ocr),
        "mistral/up",
        "http://127.0.0.1:9/v1",
    )
    .await;
    let XaiMistralResult::Native(result) = answer else {
        panic!("wrong result")
    };
    assert!(matches!(*result, dispatch::Result::Ocr(CallType::Ocr)));
}

#[tokio::test]
async fn native_realtime_executes_through_the_dispatcher() {
    let event = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
    let answer = native(
        Action::RealtimeEvent { event },
        "xai/up",
        "http://127.0.0.1:9/v1",
    )
    .await;
    let XaiMistralResult::Native(result) = answer else {
        panic!("wrong result")
    };
    assert!(matches!(
        *result,
        dispatch::Result::RealtimeEvent {
            event: None,
            close: None,
            ..
        }
    ));
}

#[test]
fn native_actions_check_the_provider_slug() {
    let Err(error) = XaiMistral.prepare(
        &OperationRequest::XaiMistral(XaiMistralRequest::Models),
        &target("mistral/up"),
        &catalog(),
    ) else {
        panic!("mistral model discovery is unsupported")
    };
    assert!(matches!(
        error,
        OperationError::UnavailableAdapter { provider } if provider == "xai_mistral"
    ));
    let ocr = Action::Ocr(CallType::Ocr);
    let request = OperationRequest::XaiMistral(XaiMistralRequest::Native(Box::new(ocr)));
    let Err(error) = XaiMistral.prepare(&request, &target("xai/up"), &catalog()) else {
        panic!("xai ocr is unsupported")
    };
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation {
            provider,
            operation,
        } if provider == "xai_mistral" && operation == "ocr"
    ));
    let session =
        Action::RealtimeSession(serde_json::from_str(r#"{"type":"session.update"}"#).unwrap());
    let request = OperationRequest::XaiMistral(XaiMistralRequest::Native(Box::new(session)));
    let Err(error) = XaiMistral.prepare(&request, &target("mistral/up"), &catalog()) else {
        panic!("mistral realtime is unsupported")
    };
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation { operation, .. } if operation == "realtime"
    ));
    let files = Action::ReadCollection;
    let request = OperationRequest::XaiMistral(XaiMistralRequest::Native(Box::new(files)));
    let Err(error) = XaiMistral.prepare(&request, &target("codestral/fim"), &catalog()) else {
        panic!("codestral files are unsupported")
    };
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation { operation, .. } if operation == "files"
    ));
}

#[tokio::test]
async fn the_adapter_does_not_send_native_plans() {
    let deployment = target("xai/up");
    let request =
        OperationRequest::XaiMistral(XaiMistralRequest::Native(Box::new(Action::ReadCollection)));
    let prepared = XaiMistral
        .prepare(&request, &deployment, &catalog())
        .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let Err(error) = XaiMistral.execute(&client, &prepared, &deployment).await else {
        panic!("the adapter must not send a native plan")
    };
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation { operation, .. } if operation == "files"
    ));
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    let Err(error) = XaiMistral.decode(&prepared, Upstream::Buffered(raw)) else {
        panic!("the adapter must not decode a native plan")
    };
    assert!(matches!(error, OperationError::UnsupportedOperation { .. }));
}
