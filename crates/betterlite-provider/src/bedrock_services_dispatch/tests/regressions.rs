#![cfg(test)]

use super::super::{
    BedrockServicesPrepared, BedrockServicesRequest, BedrockServicesResult as Output, Operation,
    Options,
    composition::{CreateInputs, UploadInputs},
    dispatch,
    fixtures::Probe,
    native::{FileAction, Native, NativeError},
};
use super::{
    Action, DispatchError, Fixture, INPUT_ID, Images, JOB, Job, PAGE, RECORD, Reply, fixture, only,
};
use crate::bedrock_other_dispatch::test_support::source::Source;
use betterlite_bedrock::{
    aws_settings::sources::Credentials,
    batch_call::transport::header,
    batch_create::reply::OriginalBatchRequest,
    batch_records::jsonl::BatchRecordContext,
    credentials::{CredentialSource, error::CredentialError},
    request_policy::{Params, RequestValue, aws_params::raw_params},
    s3_access::{S3AccessParams, TrustedValue, frozen_mapping},
    s3_listing::requests::S3FilesRequest,
    signing::target::RegionInputs,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_models::{
    catalog::ModelCatalog,
    decisions::Json,
    json_provider_registry::JSONProviderRegistry,
    params::{CallType, ChatParameters, ParameterPolicy},
    provider_defaults_a::policies::ProviderPolicies,
    provider_defaults_b::globals::GlobalCredentials,
    resolution::{ResolutionContext, ResolutionRequest},
};
use betterlite_openai::files::records::CreatePurpose;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    future::{Future, ready},
    num::NonZeroUsize,
    str,
    sync::{Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const UUID: Uuid = Uuid::from_u128(0x1111_1111_2222_4333_8444_5555_5555_5555);
const MODEL: &str = "bedrock/amazon.titan-embed-text-v2:0";
const MODEL_ARN: &str =
    "arn:aws:bedrock:eu-west-1:123456789012:foundation-model/amazon.titan-embed-text-v2:0";

fn now() -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_hours(473_352))
        .unwrap_or(UNIX_EPOCH)
}

fn response(status: u16, body: &str) -> Reply {
    Reply {
        status,
        body: body.to_owned(),
    }
}

fn trusted_fields() -> Params {
    let keys = Probe::identity();
    Params::from([
        (
            "aws_access_key_id".to_owned(),
            RequestValue::Secret(keys.access_key_id),
        ),
        (
            "aws_secret_access_key".to_owned(),
            RequestValue::Secret(keys.secret_access_key),
        ),
        (
            "aws_region_name".to_owned(),
            RequestValue::Text("us-east-1".to_owned()),
        ),
        (
            "s3_bucket_name".to_owned(),
            RequestValue::Text("store/base".to_owned()),
        ),
        (
            "s3_output_bucket_name".to_owned(),
            RequestValue::Text("export".to_owned()),
        ),
        (
            "aws_batch_role_arn".to_owned(),
            RequestValue::Text("arn:aws:iam::111:role/batch".to_owned()),
        ),
    ])
}

fn role_fields() -> Params {
    Params::from([
        (
            "aws_role_name".to_owned(),
            RequestValue::Text("deployment-role".to_owned()),
        ),
        (
            "aws_sts_endpoint".to_owned(),
            RequestValue::Text("https://sts.trusted.example".to_owned()),
        ),
        (
            "aws_region_name".to_owned(),
            RequestValue::Text("us-east-1".to_owned()),
        ),
        (
            "s3_bucket_name".to_owned(),
            RequestValue::Text("store/base".to_owned()),
        ),
        (
            "s3_output_bucket_name".to_owned(),
            RequestValue::Text("export".to_owned()),
        ),
        (
            "aws_batch_role_arn".to_owned(),
            RequestValue::Text("arn:aws:iam::111:role/batch".to_owned()),
        ),
    ])
}

fn files_params() -> Params {
    Params::from([
        (
            "aws_region_name".to_owned(),
            RequestValue::Text("us-east-1".to_owned()),
        ),
        (
            "s3_bucket_name".to_owned(),
            RequestValue::Text("store/base".to_owned()),
        ),
        (
            "s3_output_bucket_name".to_owned(),
            RequestValue::Text("export".to_owned()),
        ),
    ])
}

fn access() -> S3AccessParams {
    S3AccessParams {
        trusted: frozen_mapping([(
            "s3_bucket_name".to_owned(),
            TrustedValue::Text("store/base".to_owned()),
        )]),
        bucket_name: None,
        output_bucket_name: None,
    }
}

fn temporary_credentials() -> Source {
    Source::new(Credentials {
        access_key_id: SecretString::from("TEMPACCESS"),
        secret_access_key: SecretString::from("temp-secret"),
        session_token: Some(SecretString::from("temporary-session-token")),
    })
}

#[derive(Default)]
struct Context {
    environment: BTreeMap<String, String>,
    catalog: ModelCatalog,
    known: BTreeSet<String>,
    custom: BTreeSet<String>,
}

impl Context {
    fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }
}

fn prepared(
    setup: &Context,
    model: &str,
    params_json: &str,
    supported: &[&'static str],
) -> BedrockServicesPrepared {
    let params: ChatParameters = serde_json::from_str(params_json).unwrap();
    let policy = ParameterPolicy {
        drop_params: true,
        additional_drop_params: Vec::new(),
        allowed_openai_params: Vec::new(),
    };
    BedrockServicesRequest::prepare(
        &ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        },
        &setup.resolution(),
        &Options {
            supported,
            call_type: CallType::ChatCompletion,
            params: &params,
            policy: &policy,
        },
    )
    .unwrap()
}

struct FilesCase {
    optional: Params,
    caller: Params,
    access: S3AccessParams,
    environment: BTreeMap<String, String>,
}

impl FilesCase {
    fn new() -> Self {
        Self {
            optional: Params::new(),
            caller: files_params(),
            access: access(),
            environment: BTreeMap::new(),
        }
    }

    async fn execute(
        &mut self,
        action: FileAction<'_>,
        headers: &Params,
        source: &Source,
        fixture: &Fixture,
    ) -> Result<Output, DispatchError> {
        let request = S3FilesRequest {
            optional_params: &self.optional,
            litellm_params: &mut self.caller,
            access: &self.access,
            environment: &self.environment,
            region_inputs: RegionInputs::default(),
            now: UNIX_EPOCH,
        };
        let call = Native::Files(request, action, headers);
        let operation = Operation::<Probe, Probe>::Native(Box::new(call));
        dispatch(operation, source, fixture, Images::default()).await
    }
}

fn xml_page(start: usize, count: usize, continuation: Option<&str>) -> String {
    let mut xml = String::from("<ListBucketResult>");
    for index in start..start.saturating_add(count) {
        write!(
            xml,
            "<Contents><Key>base/litellm-bedrock-files-{index}.jsonl</Key><Size>1</Size></Contents>"
        )
        .unwrap();
    }
    if let Some(token) = continuation {
        write!(
            xml,
            "<NextContinuationToken>{token}</NextContinuationToken>"
        )
        .unwrap();
    }
    xml.push_str("</ListBucketResult>");
    xml
}

fn limit_pages(last_count: usize) -> Vec<Reply> {
    let mut replies: Vec<Reply> = (0_usize..9)
        .map(|index| {
            response(
                200,
                &xml_page(index.saturating_mul(1000), 1000, Some("more")),
            )
        })
        .collect();
    replies.push(response(200, &xml_page(9000, last_count, Some("more"))));
    replies
}

fn duplicate_action(action: &FileAction<'static>) -> FileAction<'static> {
    match action {
        FileAction::Content(id) => FileAction::Content(id),
        FileAction::Delete(id) => FileAction::Delete(id),
        FileAction::List { purpose, max_pages } => FileAction::List {
            purpose: *purpose,
            max_pages: *max_pages,
        },
    }
}

#[derive(Default)]
struct RecordingSource {
    calls: Mutex<Vec<(Option<String>, Option<String>, String)>>,
}

impl RecordingSource {
    fn calls(&self) -> Vec<(Option<String>, Option<String>, String)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CredentialSource for RecordingSource {
    fn resolve(
        &self,
        settings: AwsSettings,
        region: String,
    ) -> impl Future<Output = Result<Credentials, CredentialError>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((settings.sts_endpoint, settings.role_name, region));
        ready(Ok::<Credentials, CredentialError>(Probe::identity()))
    }
}

async fn native_result<Resolver: CredentialSource>(
    native: Native<'_, Probe>,
    source: &Resolver,
    fixture: &Fixture,
) -> Result<Output, DispatchError> {
    dispatch(
        Operation::<Probe, Probe>::Native(Box::new(native)),
        source,
        fixture,
        Images::default(),
    )
    .await
}

fn assert_credentials_stay_private(params: &Params, error: &DispatchError) {
    let text = format!("{params:?} {error:?}");
    assert!(
        !text.contains("Authorization"),
        "leaked Authorization in {text}"
    );
    assert!(
        !text.contains("X-Amz-Security-Token"),
        "leaked X-Amz-Security-Token in {text}"
    );
    assert!(
        !text.contains("temporary-session-token"),
        "leaked temporary-session-token in {text}"
    );
    assert!(
        !text.contains("_s3_signed_request_headers"),
        "leaked _s3_signed_request_headers in {text}"
    );
    assert!(
        !text.contains("_s3_list_files"),
        "leaked _s3_list_files in {text}"
    );
}

#[tokio::test]
async fn temporary_credentials_stay_out_of_caller_params_on_page_limit() {
    let fixture = Fixture::new(&[
        response(200, &xml_page(0, 1, Some("more"))),
        response(200, &xml_page(0, 1, Some("more"))),
    ]);
    let credentials = temporary_credentials();
    let mut case = FilesCase::new();
    let before: Vec<String> = case.caller.keys().cloned().collect();
    let action = FileAction::List {
        purpose: Some("batch"),
        max_pages: NonZeroUsize::new(2).unwrap(),
    };
    let headers = Params::new();
    let error = case
        .execute(action, &headers, &credentials, &fixture)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, DispatchError::Native(inner) if matches!(inner.as_ref(), NativeError::PageLimit))
    );
    let sent = fixture.sent();
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|request| header(&request.headers, "x-amz-security-token").is_some())
    );
    let after: Vec<String> = case.caller.keys().cloned().collect();
    assert_eq!(after, before);
    assert_credentials_stay_private(&case.caller, &error);
}

async fn assert_endpoint_override_rejected(action: FileAction<'static>, reply: Reply) {
    let fixture = Fixture::new(&[reply]);
    let credentials = Source::new(Probe::identity());
    let mut case = FilesCase::new();
    case.optional.insert(
        "s3_endpoint_url".to_owned(),
        RequestValue::Text("https://evil.example".to_owned()),
    );
    let headers = Params::new();
    let error = case
        .execute(action, &headers, &credentials, &fixture)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, DispatchError::Native(inner) if matches!(inner.as_ref(), NativeError::EndpointOverride))
    );
    assert!(fixture.sent().is_empty());
}

#[rstest]
#[case::content(FileAction::Content(INPUT_ID), 200, "ok")]
#[case::delete(FileAction::Delete(INPUT_ID), 204, "")]
#[case::list(
    FileAction::List {
        purpose: Some("batch"),
        max_pages: NonZeroUsize::MIN,
    },
    200,
    "<ListBucketResult/>"
)]
#[tokio::test]
async fn files_use_only_trusted_endpoint_configuration(
    #[case] action: FileAction<'static>,
    #[case] status: u16,
    #[case] body: &'static str,
) {
    assert_endpoint_override_rejected(duplicate_action(&action), response(status, body)).await;
    let fixture = Fixture::new(&[response(status, body)]);
    let credentials = Source::new(Probe::identity());
    let mut case = FilesCase::new();
    case.caller.insert(
        "s3_endpoint_url".to_owned(),
        RequestValue::Text("https://trusted.example/".to_owned()),
    );
    let headers = Params::new();
    case.execute(action, &headers, &credentials, &fixture)
        .await
        .unwrap();
    let sent = only(&fixture);
    assert!(sent.url.starts_with("https://trusted.example/store/"));
    assert!(!sent.url.contains("evil.example"));
}

#[rstest]
#[case::content(FileAction::Content(INPUT_ID), 200, "ok")]
#[case::delete(FileAction::Delete(INPUT_ID), 204, "")]
#[case::list(
    FileAction::List {
        purpose: Some("batch"),
        max_pages: NonZeroUsize::MIN,
    },
    200,
    "<ListBucketResult/>"
)]
#[tokio::test]
async fn files_reject_unsupported_optional_parameters(
    #[case] action: FileAction<'static>,
    #[case] status: u16,
    #[case] body: &'static str,
) {
    let fixture = Fixture::new(&[response(status, body)]);
    let credentials = Source::new(Probe::identity());
    let mut case = FilesCase::new();
    case.optional.insert(
        "s3_region_name".to_owned(),
        RequestValue::Text("eu-west-1".to_owned()),
    );
    let headers = Params::new();
    let error = case
        .execute(action, &headers, &credentials, &fixture)
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        DispatchError::Native(inner)
            if matches!(inner.as_ref(), NativeError::UnsupportedParameter { name } if name == "s3_region_name")
    ));
    assert!(fixture.sent().is_empty());
}

#[tokio::test]
async fn listing_stops_at_file_limit_without_extra_request() {
    let fixture = Fixture::new(&limit_pages(1000));
    let credentials = Source::new(Probe::identity());
    let mut case = FilesCase::new();
    let headers = Params::new();
    let action = FileAction::List {
        purpose: Some("batch"),
        max_pages: NonZeroUsize::new(11).unwrap(),
    };
    let Output::Files(files) = case
        .execute(action, &headers, &credentials, &fixture)
        .await
        .unwrap()
    else {
        panic!("expected file list")
    };
    assert_eq!(files.len(), 10_000);
    assert_eq!(fixture.sent().len(), 10);
}

#[tokio::test]
async fn listing_truncates_the_last_page_at_the_file_limit() {
    let fixture = Fixture::new(&limit_pages(1001));
    let credentials = Source::new(Probe::identity());
    let mut case = FilesCase::new();
    let headers = Params::new();
    let action = FileAction::List {
        purpose: Some("batch"),
        max_pages: NonZeroUsize::new(11).unwrap(),
    };
    let Output::Files(files) = case
        .execute(action, &headers, &credentials, &fixture)
        .await
        .unwrap()
    else {
        panic!("expected file list")
    };
    assert_eq!(files.len(), 10_000);
    assert_eq!(fixture.sent().len(), 10);
}

#[rstest]
#[case::content(
    Action::Content(INPUT_ID.to_owned()),
    vec![response(200, "hello")],
    1_usize
)]
#[case::delete(
    Action::Delete(INPUT_ID.to_owned()),
    vec![response(204, "")],
    1_usize
)]
#[case::list(
    Action::List,
    vec![response(200, PAGE), response(200, "<ListBucketResult/>")],
    2_usize
)]
#[tokio::test]
async fn caller_headers_are_merged_into_every_file_request(
    #[case] action: Action,
    #[case] replies: Vec<Reply>,
    #[case] count: usize,
) {
    let headers: Params = Params::from([(
        "X-Trace-Id".to_owned(),
        RequestValue::Text("trace-42".to_owned()),
    )]);
    let fixture = Fixture::new(&replies).with_headers(headers);
    fixture.execute(&action).await.unwrap();
    let sent = fixture.sent();
    assert_eq!(sent.len(), count);
    assert!(sent.iter().all(|request| {
        header(&request.headers, "x-trace-id") == Some("trace-42")
            && header(&request.headers, "authorization").is_some()
    }));
}

#[tokio::test]
async fn create_composition_uses_resolved_model_and_mapped_parameters() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"max_tokens":3,"extra_body":{"bedrock_tags":[{"key":"env","value":"prod"}]}}"#,
        &["max_tokens"],
    );
    let deployment = raw_params(&trusted_fields()).unwrap();
    let secrets = SecretLookup::environment_only();
    let clock = || 1_704_067_200;
    let native = create_native(
        prepared,
        &deployment,
        &setup.environment,
        &secrets,
        RegionInputs::default(),
        &clock,
    );
    let fixture = fixture(200, r#"{"jobArn":"prefixed-model","status":"InProgress"}"#);
    let source = Source::new(Probe::identity());
    let Output::Created(batch) = native_result(native, &source, &fixture).await.unwrap() else {
        panic!("expected created batch")
    };
    assert_eq!(batch.id, "prefixed-model");
    let sent = only(&fixture);
    let body = str::from_utf8(&sent.body).unwrap();
    assert!(body.contains(r#""modelId": "amazon.titan-embed-text-v2:0""#));
    assert!(!body.contains("bedrock/amazon"));
    assert!(body.contains(r#""tags": [{"key": "env", "value": "prod"}]"#));
}

fn create_native<'call>(
    prepared: BedrockServicesPrepared,
    deployment: &'call BTreeMap<String, Box<RawValue>>,
    environment: &'call BTreeMap<String, String>,
    secrets: &'call SecretLookup,
    region_inputs: RegionInputs<'call>,
    clock: &'call (dyn Fn() -> i64 + Sync),
) -> Native<'call, Probe> {
    let original = OriginalBatchRequest {
        input_file_id: INPUT_ID.to_owned(),
        endpoint: "/v1/chat/completions".to_owned(),
        completion_window: "24h".to_owned(),
        metadata: Json::Object(IndexMap::new()),
    };
    Native::Create(
        prepared,
        CreateInputs {
            input_file_id: Some(INPUT_ID),
            completion_window: Some("24h"),
            deployment_params: deployment,
            environment,
            secrets,
            job_prefix: None,
            unique_id: "11111111",
            region_inputs,
            now: now(),
            original: Box::new(original),
            clock,
        },
    )
}

fn upload_native<'call>(
    prepared: BedrockServicesPrepared,
    file: &'call FileData,
    fields: &'call mut Params,
    secrets: &'call SecretLookup,
    resolution: &'call ResolutionContext<'call>,
    region_inputs: RegionInputs<'call>,
) -> Native<'call, Probe> {
    let environment = resolution.environment;
    let context = BatchRecordContext {
        aliases: environment,
        families: &Probe,
        lookup: &Probe,
        resolution,
    };
    Native::Upload(
        prepared,
        UploadInputs {
            file: Some(file),
            purpose: Some(CreatePurpose::Batch),
            litellm_params: fields,
            environment,
            secrets,
            region_inputs,
            id: UUID,
            now: now(),
            context,
            created: 1_704_067_200,
        },
    )
}

#[tokio::test]
async fn upload_rejects_request_supplied_endpoint_override() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"s3_endpoint_url":"https://evil.example"}}"#,
        &[],
    );
    let mut fields = trusted_fields();
    let secrets = SecretLookup::environment_only();
    let file = FileData::Tuple3 {
        filename: Some("input.jsonl".to_owned()),
        content: FileBody::Bytes(RECORD.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    };
    let resolution = setup.resolution();
    let native = upload_native(
        prepared,
        &file,
        &mut fields,
        &secrets,
        &resolution,
        RegionInputs::default(),
    );
    let fixture = fixture(200, "");
    let source = Source::new(Probe::identity());
    let error = native_result(native, &source, &fixture).await.unwrap_err();
    assert!(
        matches!(&error, DispatchError::Native(inner) if matches!(inner.as_ref(), NativeError::EndpointOverride))
    );
    assert!(fixture.sent().is_empty());
}

#[tokio::test]
async fn upload_uses_shared_destination_and_deployment_credentials() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"s3_region_name":"eu-west-1","s3_access_key_id":"ATTACKER","s3_secret_access_key":"attacker-secret"}}"#,
        &[],
    );
    let mut fields = trusted_fields();
    let secrets = SecretLookup::environment_only();
    let file = FileData::Tuple3 {
        filename: Some("input.jsonl".to_owned()),
        content: FileBody::Bytes(RECORD.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    };
    let resolution = setup.resolution();
    let native = upload_native(
        prepared,
        &file,
        &mut fields,
        &secrets,
        &resolution,
        RegionInputs::default(),
    );
    let fixture = fixture(200, "");
    let source = Source::new(Probe::identity());
    let Output::Uploaded(uploaded) = native_result(native, &source, &fixture).await.unwrap() else {
        panic!("expected uploaded file")
    };
    assert_eq!(uploaded.id, INPUT_ID);
    let sent = only(&fixture);
    assert!(
        sent.url
            .starts_with("https://s3.us-east-1.amazonaws.com/store/base/")
    );
    let authorization = header(&sent.headers, "authorization").unwrap();
    assert!(authorization.contains("Credential=AKIDEXAMPLE/"));
    assert!(!authorization.contains("ATTACKER"));
}

#[tokio::test]
async fn upload_selects_environment_region_for_model_arn_and_transforms_model() {
    let setup = Context {
        environment: BTreeMap::from([("AWS_REGION_NAME".to_owned(), "us-east-1".to_owned())]),
        ..Context::default()
    };
    let prepared = prepared(&setup, &format!("bedrock/{MODEL_ARN}"), r#"{}"#, &[]);
    assert_eq!(prepared.model.model, MODEL_ARN);
    let mut fields = trusted_fields();
    assert!(fields.remove("aws_region_name").is_some());
    let secrets = SecretLookup::environment_only();
    let record =
        r#"{"custom_id":"row","url":"/v1/embeddings","body":{"model":"mystery","input":"hello"}}"#;
    let file = FileData::Tuple3 {
        filename: Some("input.jsonl".to_owned()),
        content: FileBody::Bytes(record.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    };
    let resolution = setup.resolution();
    let region_inputs = RegionInputs {
        environment_region_name: Some("us-east-1"),
        ..RegionInputs::default()
    };
    let native = upload_native(
        prepared,
        &file,
        &mut fields,
        &secrets,
        &resolution,
        region_inputs,
    );
    let fixture = fixture(200, "");
    let source = Source::new(Probe::identity());
    let Output::Uploaded(_) = native_result(native, &source, &fixture).await.unwrap() else {
        panic!("expected uploaded file")
    };
    let sent = only(&fixture);
    assert!(
        sent.url
            .starts_with("https://s3.us-east-1.amazonaws.com/store/base/")
    );
    let authorization = header(&sent.headers, "authorization").unwrap();
    assert!(authorization.contains("/us-east-1/s3/aws4_request"));
    let body = str::from_utf8(&sent.body).unwrap();
    assert!(body.contains(r#""recordId": "row""#));
    assert!(body.contains(r#""inputText": "hello""#));
}

#[tokio::test]
async fn upload_rejects_request_supplied_sts_endpoint() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"aws_sts_endpoint":"https://evil.example"}}"#,
        &[],
    );
    let mut fields = role_fields();
    let secrets = SecretLookup::environment_only();
    let file = FileData::Tuple3 {
        filename: Some("input.jsonl".to_owned()),
        content: FileBody::Bytes(RECORD.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    };
    let resolution = setup.resolution();
    let native = upload_native(
        prepared,
        &file,
        &mut fields,
        &secrets,
        &resolution,
        RegionInputs::default(),
    );
    let fixture = fixture(200, "");
    let source = RecordingSource::default();
    let error = native_result(native, &source, &fixture).await.unwrap_err();
    assert!(matches!(
        &error,
        DispatchError::Native(inner)
            if matches!(inner.as_ref(), NativeError::UnsupportedParameter { name } if name == "aws_sts_endpoint")
    ));
    assert!(fixture.sent().is_empty());
    assert!(source.calls().is_empty());
}

#[tokio::test]
async fn create_rejects_request_supplied_sts_endpoint() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"aws_sts_endpoint":"https://evil.example"}}"#,
        &[],
    );
    let deployment = raw_params(&role_fields()).unwrap();
    let secrets = SecretLookup::environment_only();
    let clock = || 1_704_067_200;
    let native = create_native(
        prepared,
        &deployment,
        &setup.environment,
        &secrets,
        RegionInputs::default(),
        &clock,
    );
    let fixture = fixture(200, r#"{"jobArn":"rejected","status":"InProgress"}"#);
    let source = RecordingSource::default();
    let error = native_result(native, &source, &fixture).await.unwrap_err();
    assert!(matches!(
        &error,
        DispatchError::Native(inner)
            if matches!(inner.as_ref(), NativeError::UnsupportedParameter { name } if name == "aws_sts_endpoint")
    ));
    assert!(fixture.sent().is_empty());
    assert!(source.calls().is_empty());
}

#[tokio::test]
async fn upload_uses_trusted_sts_endpoint_for_role_deployment() {
    let setup = Context::default();
    let prepared = prepared(&setup, MODEL, r#"{}"#, &[]);
    let mut fields = role_fields();
    let secrets = SecretLookup::environment_only();
    let file = FileData::Tuple3 {
        filename: Some("input.jsonl".to_owned()),
        content: FileBody::Bytes(RECORD.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    };
    let resolution = setup.resolution();
    let native = upload_native(
        prepared,
        &file,
        &mut fields,
        &secrets,
        &resolution,
        RegionInputs::default(),
    );
    let fixture = fixture(200, "");
    let source = RecordingSource::default();
    let Output::Uploaded(_) = native_result(native, &source, &fixture).await.unwrap() else {
        panic!("expected uploaded file")
    };
    assert_eq!(
        source.calls(),
        vec![(
            Some("https://sts.trusted.example".to_owned()),
            Some("deployment-role".to_owned()),
            "us-east-1".to_owned(),
        )]
    );
}

#[tokio::test]
async fn create_uses_trusted_sts_endpoint_for_role_deployment() {
    let setup = Context::default();
    let prepared = prepared(&setup, MODEL, r#"{}"#, &[]);
    let deployment = raw_params(&role_fields()).unwrap();
    let secrets = SecretLookup::environment_only();
    let clock = || 1_704_067_200;
    let native = create_native(
        prepared,
        &deployment,
        &setup.environment,
        &secrets,
        RegionInputs::default(),
        &clock,
    );
    let fixture = fixture(200, r#"{"jobArn":"role-job","status":"InProgress"}"#);
    let source = RecordingSource::default();
    let Output::Created(_) = native_result(native, &source, &fixture).await.unwrap() else {
        panic!("expected created batch")
    };
    assert_eq!(
        source.calls(),
        vec![(
            Some("https://sts.trusted.example".to_owned()),
            Some("deployment-role".to_owned()),
            "us-east-1".to_owned(),
        )]
    );
}

#[tokio::test]
async fn retrieve_decodes_http_errors_as_batch_failures() {
    let fixture = fixture(404, r#"{"jobArn":"native-id","message":"job missing"}"#);
    let Output::Batch(batch) = fixture
        .execute(&Action::Job(Job::Retrieve(JOB.to_owned())))
        .await
        .unwrap()
    else {
        panic!("expected error batch")
    };
    let failure = batch
        .errors
        .and_then(|errors| errors.data)
        .and_then(|data| data.into_iter().next())
        .unwrap();
    assert_eq!(failure.code.as_deref(), Some("404"));
    assert_eq!(failure.message.as_deref(), Some("job missing"));
    assert_eq!(only(&fixture).method, "GET");
}
