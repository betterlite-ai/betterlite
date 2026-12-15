#![cfg(test)]
use super::{
    Action, BatchStatus, COMPLETED, DispatchError, Fixture, INPUT_ID, JOB, Job, NativeError, PAGE,
    Reply, deployment, fixture, header, invoke, only,
};
#[tokio::test]
async fn bedrock_services_dispatch_credential_identity_isolation() {
    let settings = deployment();
    let (_, runtime, _) = settings.bedrock().unwrap();
    let chain = &runtime.credentials;
    let first = fixture(200, "a");
    let second = fixture(200, "b");
    let read = Action::Content(INPUT_ID.to_owned());
    first.execute_as(&read, "one-access", chain).await.unwrap();
    second.execute_as(&read, "two-access", chain).await.unwrap();
    let one = only(&first);
    let two = only(&second);
    assert_eq!(one.url, two.url);
    assert!(
        header(&one.headers, "authorization")
            .unwrap()
            .contains("Credential=one-access/")
    );
    assert!(
        header(&two.headers, "authorization")
            .unwrap()
            .contains("Credential=two-access/")
    );
    assert_ne!(one.headers, two.headers);
}

#[tokio::test]
async fn bedrock_services_dispatch_secret_safe_failure() {
    let call = fixture(300, "fixture-private");
    let failed = call
        .execute_as(
            &Action::Create(INPUT_ID.to_owned()),
            "private-identity",
            &deployment().bedrock().unwrap().1.credentials,
        )
        .await
        .unwrap_err();
    assert_eq!(
        format!("{failed:?}"),
        "Bedrock file or batch operation failed"
    );
    let text = format!("{failed:?} {failed} {:?}", only(&call));
    assert!(!text.contains("private-identity"));
    assert!(!text.contains("fixture-private"));
    let DispatchError::Native(source) = failed else {
        panic!("expected native failure")
    };
    assert_eq!(format!("{source:?}"), "service rejected the request");
    let NativeError::Rejected(reply) = *source else {
        panic!("expected raw response")
    };
    assert_eq!(reply.status, 300);
    assert_eq!(reply.body, b"fixture-private");
}

use super::super::{
    BedrockServicesRequest, BedrockServicesResult as Output, Options, PrepareError, fixtures::Probe,
};
use betterlite_bedrock::{
    batch_records::families::{BatchFamilies as _, Failure, Params},
    bedrock_model_capabilities::ModelInfoLookup as _,
};
use betterlite_models::{
    catalog::ModelCatalog,
    decisions::Json,
    json_provider_registry::JSONProviderRegistry,
    model_capability_predicates::CapabilityRequest,
    params::{CallType, ParameterPolicy},
    provider_defaults_a::policies::ProviderPolicies,
    provider_defaults_b::globals::GlobalCredentials,
    resolution::{ResolutionContext, ResolutionRequest},
};
use betterlite_openai::{
    reasoning_models::ReasoningCapabilities as _,
    response_params::capabilities::{ModelInfo, ResponsesCapabilities as _},
};
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};

pub(super) async fn retrieve() {
    let service = fixture(299, COMPLETED);
    let result = service
        .execute(&Action::Job(Job::Retrieve(JOB.to_owned())))
        .await
        .unwrap();
    assert_eq!(format!("{result:?}"), "BedrockServicesResult { .. }");
    let Output::Batch(batch) = result else {
        panic!("expected retrieved batch")
    };
    assert_eq!(batch.status, BatchStatus::Completed);
    assert_eq!(batch.output_file_id.as_deref(), Some("s3://store/out/"));
    let request = only(&service);
    assert_eq!(request.method, "GET");
    assert!(header(&request.headers, "authorization").is_some());
    let rejected = fixture(199, "failure");
    let error = rejected
        .execute(&Action::Job(Job::Retrieve(JOB.to_owned())))
        .await
        .unwrap_err();
    assert!(
        matches!(error,DispatchError::Native(source) if matches!(source.as_ref(),NativeError::Retrieve(_)))
    );
    let missing = fixture(404, r#"{"jobArn":"native-id","message":"job not found"}"#);
    let Output::Batch(failed) = missing
        .execute(&Action::Job(Job::Retrieve(JOB.to_owned())))
        .await
        .unwrap()
    else {
        panic!("expected error batch")
    };
    let failure = failed
        .errors
        .and_then(|errors| errors.data)
        .and_then(|data| data.into_iter().next())
        .unwrap();
    assert_eq!(failure.code.as_deref(), Some("404"));
    assert_eq!(failure.message.as_deref(), Some("job not found"));
}

pub(super) async fn page_limit() {
    let page = Reply {
        status: 200,
        body: PAGE.to_owned(),
    };
    let service = Fixture::new(&[page.clone(), page]);
    let failure = service.execute(&Action::List).await.unwrap_err();
    assert!(
        matches!(failure, DispatchError::Native(source) if matches!(*source, NativeError::PageLimit))
    );
    assert_eq!(service.sent().len(), 2);
}

pub(super) fn parameters() {
    let resolution = ResolutionContext {
        catalog: &ModelCatalog::default(),
        known_model_names: &BTreeSet::new(),
        custom_providers: &BTreeSet::new(),
        environment: &BTreeMap::new(),
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let params = serde_json::from_str(r#"{"max_tokens":3,"temperature":0.2}"#).unwrap();
    let policy = ParameterPolicy {
        drop_params: true,
        additional_drop_params: Vec::new(),
        allowed_openai_params: Vec::new(),
    };
    let prepare = |model| {
        BedrockServicesRequest::prepare(
            &ResolutionRequest {
                model,
                custom_llm_provider: None,
                api_key: None,
                api_base: None,
            },
            &resolution,
            &Options {
                supported: &["max_tokens"],
                call_type: CallType::ChatCompletion,
                params: &params,
                policy: &policy,
            },
        )
    };
    let prepared = prepare("bedrock/amazon.nova-pro-v1:0").unwrap();
    assert_eq!(prepared.model.model, "amazon.nova-pro-v1:0");
    assert!(format!("{prepared:?}").contains("BedrockServicesPrepared"));
    assert!(prepared.parameters.standard.contains_key("max_tokens"));
    assert_eq!(prepared.parameters.dropped_fields, ["temperature"]);
    let wrong = prepare("openai/gpt-4o").unwrap_err();
    assert!(matches!(wrong, PrepareError::Provider));
    assert_eq!(format!("{wrong:?}"), wrong.to_string());
}

#[rstest]
#[case::anthropic_params(async { Probe.anthropic_params("test", &Params::new()).await.unwrap_err() })]
#[case::anthropic_body(async { Probe.anthropic_body("test", &[], &Params::new()).await.unwrap_err() })]
#[case::nova_body(async { Probe.nova_body("test", &[], &Params::new()).await.unwrap_err() })]
#[case::responses_to_chat(async { Probe.responses_to_chat(&Json::Null).await.unwrap_err() })]
#[tokio::test]
async fn fixture_limits_uploads_to_embedding_records<F>(#[case] reject: F)
where
    F: Future<Output = Failure>,
{
    assert_eq!(
        reject.await.to_string(),
        "batch fixture accepts embedding records only"
    );
}

#[tokio::test]
async fn fixture_identifies_batch_jsonl_without_model_metadata() {
    let probe = Probe;
    assert!(probe.is_batch_jsonl(Some("batch"), Some("application/jsonl"), Some(b"{}")));
    assert!(!probe.is_batch_jsonl(Some("assistants"), None, None));
    assert!(
        probe
            .bedrock_model_info("test")
            .await
            .unwrap()
            .fields
            .is_empty()
    );
}

#[tokio::test]
async fn fixture_has_no_reasoning_overrides() {
    let mut probe = Probe;
    let request = CapabilityRequest {
        model: "openai.gpt-oss-120b",
        custom_llm_provider: None,
    };
    let key = "supports_reasoning";
    assert!(!probe.supports_factory(&request, key).await);
    assert_eq!(probe.declared_value_factory(&request, key).await, None);
    assert!(!probe.is_explicitly_disabled_factory(&request, key).await);
    assert!(!probe.supports_response_schema(&request).await);
    assert!(!probe.catalogue_declares_default());
    assert!(matches!(
        probe.model_info(request.model).await,
        ModelInfo::Unavailable
    ));
}

use super::super::{
    Operation,
    native::{AsyncJob, Native},
};
use crate::bedrock_other_dispatch::test_support::{
    Prepared, client::Reply as Response, factory::Factory, source::Source,
};
use betterlite_bedrock::{
    batch_call::async_status::AsyncStatusCall, embedding_jobs::status::StatusServices,
};
use std::time::UNIX_EPOCH;

pub(super) async fn embedding_status() {
    let arn = "arn:aws:bedrock:us-east-1:123456789012:async-invoke/job-1";
    let reply = Response::status(
        200,
        r#"{"invocationArn":"arn:aws:bedrock:us-east-1:123456789012:async-invoke/job-1","modelArn":"arn:aws:bedrock:us-east-1::foundation-model/model","status":"completed","submitTime":1705314600,"lastModifiedTime":1705314700,"endTime":1705314800,"outputDataConfig":{"s3OutputDataConfig":{"s3Uri":"s3://store/out/result.jsonl"}}}"#,
    );
    let factory = Factory::queued(&[reply]);
    let setup = Prepared::new().unwrap();
    let services = StatusServices {
        source: &Source::new(Probe::identity()),
        secrets: &setup.secrets,
        region_worker: &setup.workers,
        factory: &factory,
        signing: &setup.signing,
    };
    let call = AsyncStatusCall {
        invocation_arn: arn,
        region: "us-east-1",
        optional_params: &mut BTreeMap::new(),
        environment: &BTreeMap::new(),
        now: UNIX_EPOCH,
    };
    let operation = Native::AsyncStatus(AsyncJob::status(call, &services, None));
    let Output::Batch(batch) = invoke(Operation::Native(Box::new(operation)))
        .await
        .unwrap()
    else {
        panic!("expected async invocation")
    };
    assert_eq!(batch.id, arn);
    assert_eq!(batch.endpoint, "/v1/embeddings");
    assert_eq!(batch.status, BatchStatus::Completed);
    assert_eq!(factory.seen.requests().len(), 1);
}
