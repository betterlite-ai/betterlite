#![cfg(test)]

use super::{
    Action, Context, DispatchError, Fixture, Operation, Output, Probe, ResolutionContext,
    ResolutionRequest, fixture, only,
};
use crate::{
    bedrock_interactive_dispatch::responses::{AwsRequest, BodyRequest},
    bedrock_services_dispatch::{PrepareError, ResponsesCall, tests::invoke},
};
use betterlite_bedrock::{
    batch_call::transport::header, responses::request::FetchMode, signing::target::RegionInputs,
};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_openai::{
    reasoning_models::DropParams,
    response_input::ResponsesInput,
    response_params::{bundled::BundledReasoningModels, params::ResponsesParams},
};
use indexmap::IndexMap;
use secrecy::SecretString;
use std::{
    collections::{BTreeMap, BTreeSet},
    str::from_utf8,
    time::{Duration, UNIX_EPOCH},
};

#[tokio::test]
async fn responses_uses_resolved_api_base_and_bearer_key() {
    let fixture = fixture(200, "{}");
    let action = Action::Images {
        url: "https://images.example/file.png".to_owned(),
        data: Some("data:image/png;base64,QQ==".to_owned()),
        batch: false,
        api_base: Some("https://resolved.example/openai/v1/responses".to_owned()),
        api_key: Some(SecretString::from("resolved-key")),
        leaf_api_base: None,
        leaf_api_key: None,
    };
    fixture.execute(&action).await.unwrap();
    let request = only(&fixture);
    assert_eq!(request.url, "https://resolved.example/openai/v1/responses");
    assert_eq!(
        header(&request.headers, "authorization"),
        Some("Bearer resolved-key")
    );
    let body = from_utf8(&request.body).unwrap();
    assert!(body.contains(r#""model": "openai.gpt-oss-120b""#));
}

#[tokio::test]
async fn responses_rejects_conflicting_api_keys() {
    let fixture = fixture(200, "{}");
    let action = Action::Images {
        url: "https://images.example/file.png".to_owned(),
        data: Some("data:image/png;base64,QQ==".to_owned()),
        batch: false,
        api_base: None,
        api_key: Some(SecretString::from("resolved-key")),
        leaf_api_base: None,
        leaf_api_key: Some(SecretString::from("different-key")),
    };
    let error = fixture.execute(&action).await.unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Prepare(source)
            if matches!(source.as_ref(), PrepareError::ApiKeyConflict)
    ));
    assert!(fixture.sent().is_empty());
}

#[tokio::test]
async fn responses_rejects_conflicting_api_bases() {
    let fixture = fixture(200, "{}");
    let action = Action::Images {
        url: "https://images.example/file.png".to_owned(),
        data: Some("data:image/png;base64,QQ==".to_owned()),
        batch: false,
        api_base: Some("https://resolved.example/openai/v1/responses".to_owned()),
        api_key: None,
        leaf_api_base: Some("https://conflict.example/openai/v1/responses".to_owned()),
        leaf_api_key: None,
    };
    let error = fixture.execute(&action).await.unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Prepare(source)
            if matches!(source.as_ref(), PrepareError::ApiBaseConflict)
    ));
    assert!(fixture.sent().is_empty());
}

async fn inferred(
    transport: &Fixture,
    leaf_key: Option<&SecretString>,
) -> Result<Output, DispatchError> {
    let setup = Context {
        environment: BTreeMap::new(),
        catalog: ModelCatalog::parse(
            br#"{"us.openai.gpt-5.4":{"litellm_provider":"bedrock"}}"#,
            UnknownFields::Reject,
        )
        .unwrap(),
        known: BTreeSet::new(),
        custom: BTreeSet::new(),
    };
    let caller_key = SecretString::from("caller-key");
    let request = ResolutionRequest {
        model: "us.openai.gpt-5.4",
        custom_llm_provider: None,
        api_base: None,
        api_key: Some(&caller_key),
    };
    let aws = AwsRequest {
        credentials: Probe::identity(),
        api_base: None,
        aws_region_name: Some("us-east-1"),
        aws_bedrock_runtime_endpoint: None,
        environment_endpoint: None,
        region_inputs: RegionInputs::default(),
        api_key: leaf_key,
        environment_token: None,
        headers: IndexMap::new(),
        signing_params: BTreeMap::new(),
        now: UNIX_EPOCH,
    };
    send_inferred(transport, &setup.resolution(), request, aws).await
}

async fn send_inferred<'call>(
    transport: &'call Fixture,
    context: &'call ResolutionContext<'call>,
    request: ResolutionRequest<'call>,
    aws: AwsRequest<'call>,
) -> Result<Output, DispatchError> {
    let call = ResponsesCall {
        request,
        context,
        aws,
        body: BodyRequest {
            input: &ResponsesInput::Text("hello".to_owned()),
            params: &ResponsesParams::default(),
            model_info: None,
        },
        model_cost: &serde_json::from_str(
            r#"{"us.openai.gpt-5.4":{"supported_endpoints":["/v1/responses"]}}"#,
        )
        .unwrap(),
        capabilities: &mut Probe,
        drop_params: DropParams {
            global: false,
            request: false,
        },
        bundled: BundledReasoningModels::default(),
        deadline: Duration::from_secs(10),
        mode: FetchMode::Each,
        transport,
    };
    invoke(Operation::Responses(Box::new(call))).await
}

#[tokio::test]
async fn inferred_bedrock_keeps_request_key() {
    let service = fixture(200, "{}");
    inferred(&service, None).await.unwrap();
    let sent = only(&service);
    assert_eq!(
        header(&sent.headers, "authorization"),
        Some("Bearer caller-key")
    );
}

#[tokio::test]
async fn inferred_bedrock_checks_leaf_against_request_key() {
    let service = fixture(200, "{}");
    let error = inferred(&service, Some(&SecretString::from("other-key")))
        .await
        .unwrap_err();
    assert!(
        matches!(error, DispatchError::Prepare(source) if matches!(source.as_ref(), PrepareError::ApiKeyConflict))
    );
    assert!(service.sent().is_empty());
    inferred(&service, Some(&SecretString::from("caller-key")))
        .await
        .unwrap();
    assert_eq!(
        header(&only(&service).headers, "authorization"),
        Some("Bearer caller-key")
    );
}
