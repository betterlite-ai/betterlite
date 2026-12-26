#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use uuid::Uuid;

use super::error::ContainerEntryError;
use super::run;
use crate::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCallError, ContainerCalls, ContainerReply, ContainerRouteType,
    ContainerSdkError,
};
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::container_call::ContainerCallRequest;
use crate::operation::{CallResult, Operation};

type Recorded = Vec<(ContainerRouteType, ContainerCallArgs)>;

struct Recorder {
    name: &'static str,
    calls: Mutex<Recorded>,
    fail: bool,
}

#[async_trait]
impl ContainerCalls for Recorder {
    async fn call(
        &self,
        route: ContainerRouteType,
        args: ContainerCallArgs,
    ) -> Result<ContainerReply, ContainerCallError> {
        self.calls.lock().unwrap().push((route, args));
        if self.fail {
            return Err(ContainerCallError::Sdk(ContainerSdkError::Class(
                ErrorClass::NotFound(Box::new(not_found_details())),
            )));
        }
        Ok(ContainerReply::Json(JsonValue::String(
            self.name.to_owned(),
        )))
    }
}

fn not_found_details() -> ResponseDetails<404> {
    ResponseDetails::for_provider(
        String::from("No such container"),
        Some(String::new()),
        "openai",
    )
}

fn recorder(name: &'static str, fail: bool) -> Arc<Recorder> {
    Arc::new(Recorder {
        name,
        calls: Mutex::new(Vec::new()),
        fail,
    })
}

fn args(text: &str) -> ContainerCallArgs {
    let JsonValue::Object(fields) = serde_json::from_str::<JsonValue>(text).unwrap() else {
        panic!("the fixture is not an object");
    };
    ContainerCallArgs { fields, file: None }
}

fn request(
    fields: &str,
    user_model: Option<&str>,
    router: Option<&Arc<Recorder>>,
    direct: &Arc<Recorder>,
) -> ContainerCallRequest {
    let router_port: Option<Arc<dyn ContainerCalls>> =
        router.map(|calls| -> Arc<dyn ContainerCalls> { Arc::<Recorder>::clone(calls) });
    let direct_port: Arc<dyn ContainerCalls> = Arc::<Recorder>::clone(direct);
    ContainerCallRequest {
        route: ContainerRouteType::Retrieve,
        args: args(fields),
        user_model: user_model.map(str::to_owned),
        router: router_port,
        direct: direct_port,
    }
}

#[tokio::test]
async fn entry_router_takes_the_call() {
    let router = recorder("router", false);
    let direct = recorder("direct", false);
    let fields = r#"{"container_id": "cntr_1", "api_key": "sk-x"}"#;
    let reply = run(request(fields, None, Some(&router), &direct))
        .await
        .unwrap();
    assert_eq!(
        reply,
        ContainerReply::Json(JsonValue::String(String::from("router")))
    );
    assert_eq!(
        *router.calls.lock().unwrap(),
        vec![(ContainerRouteType::Retrieve, args(fields))]
    );
    assert!(direct.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn entry_direct_with_user_model() {
    let direct = recorder("direct", false);
    let reply = run(request(
        r#"{"container_id": "cntr_1"}"#,
        Some("gpt-4o"),
        None,
        &direct,
    ))
    .await
    .unwrap();
    assert_eq!(
        reply,
        ContainerReply::Json(JsonValue::String(String::from("direct")))
    );
    assert_eq!(direct.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn entry_direct_with_api_base() {
    let direct = recorder("direct", false);
    let fields = r#"{"container_id": "cntr_1", "api_base": "http://upstream"}"#;
    run(request(fields, None, None, &direct)).await.unwrap();
    assert_eq!(direct.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn entry_not_found_without_router() {
    let direct = recorder("direct", false);
    let fields = r#"{"container_id": "cntr_1", "model": "gpt-x"}"#;
    let error = run(request(fields, None, None, &direct)).await.unwrap_err();
    let ContainerEntryError::NotFound(not_found) = error else {
        panic!("no router and no user model is model-not-found");
    };
    assert!(
        not_found
            .detail
            .error
            .starts_with("/containers/{container_id}: Invalid model name passed in model=gpt-x.")
    );
    assert!(not_found.retryable_with_model_read_through);
    assert!(direct.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn entry_errors_pass_through_unchanged() {
    let router = recorder("router", true);
    let direct = recorder("direct", false);
    let error = run(request("{}", None, Some(&router), &direct))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ContainerEntryError::Call(ContainerCallError::Sdk(ContainerSdkError::Class(
            ErrorClass::NotFound(_)
        )))
    ));
    assert!(error.class().is_some());
}

fn dispatch() -> Dispatch {
    Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog))
}

fn context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    })
}

#[tokio::test]
async fn entry_dispatch_answers_model_not_found_as_a_400() {
    let direct = recorder("direct", false);
    let missing = request(r#"{"model": "gpt-x"}"#, None, None, &direct);
    let result = dispatch()
        .execute(Operation::ContainerCall(missing), &context())
        .await;
    let Err(DispatchError::Rejected {
        status,
        error_type,
        code,
        ..
    }) = result
    else {
        panic!("model-not-found is a rejected call");
    };
    assert_eq!(status, 400);
    assert_eq!(error_type, "invalid_request_error");
    assert_eq!(code, "400");
}

#[tokio::test]
async fn entry_dispatch_maps_the_sdk_class_and_passes_replies() {
    let gateway = dispatch();
    let call_context = context();
    let direct = recorder("direct", false);
    let failing = recorder("router", true);
    let answered = gateway
        .execute(
            Operation::ContainerCall(request("{}", None, Some(&failing), &direct)),
            &call_context,
        )
        .await;
    let Err(DispatchError::Rejected { status: mapped, .. }) = answered else {
        panic!("a mapped SDK failure is a rejected call");
    };
    assert_eq!(mapped, 404);
    let routed = gateway
        .execute(
            Operation::ContainerCall(request("{}", None, Some(&direct), &direct)),
            &call_context,
        )
        .await;
    assert!(matches!(
        routed,
        Ok(CallResult::ContainerCall(ContainerReply::Json(_)))
    ));
}

#[test]
fn entry_unavailable_is_internal() {
    let error = ContainerEntryError::Call(ContainerCallError::Unavailable(String::from(
        "aretrieve_container_file",
    )));
    assert!(error.class().is_none());
    let DispatchError::Rejected {
        status, message, ..
    } = error.rejected()
    else {
        panic!("rejected always answers Rejected");
    };
    assert_eq!(status, 500);
    assert_eq!(
        message,
        "module 'litellm' has no attribute 'aretrieve_container_file'"
    );
}

#[tokio::test]
async fn entry_direct_with_null_api_key() {
    let direct = recorder("direct", false);
    let fields = r#"{"api_key":null}"#;
    run(request(fields, None, None, &direct)).await.unwrap();
    assert_eq!(
        *direct.calls.lock().unwrap(),
        vec![(ContainerRouteType::Retrieve, args(fields))]
    );
}

#[tokio::test]
async fn entry_missing_model_on_file_content() {
    let direct = recorder("direct", false);
    let mut call = request("{}", None, None, &direct);
    call.route = ContainerRouteType::RetrieveFileContent;
    let ContainerEntryError::NotFound(error) = run(call).await.unwrap_err() else {
        panic!("expected model-not-found");
    };
    assert!(error.detail.error.starts_with(
        "/containers/{container_id}/files/{file_id}/content: Invalid model name passed in model=."
    ));
    assert!(error.retryable_with_model_read_through);
    assert!(direct.calls.lock().unwrap().is_empty());
}
