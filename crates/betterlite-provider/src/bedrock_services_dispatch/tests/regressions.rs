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
    request_policy::{Params, RequestValue, aws_params::raw_params},
    s3_access::{S3AccessParams, TrustedValue, frozen_mapping},
    s3_listing::requests::S3FilesRequest,
    signing::target::RegionInputs,
};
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
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    str,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const UUID: Uuid = Uuid::from_u128(0x1111_1111_2222_4333_8444_5555_5555_5555);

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
            model: "bedrock/amazon.titan-embed-text-v2:0",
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
        xml.push_str(&format!(
            "<Contents><Key>base/litellm-bedrock-files-{index}.jsonl</Key><Size>1</Size></Contents>"
        ));
    }
    if let Some(token) = continuation {
        xml.push_str(&format!(
            "<NextContinuationToken>{token}</NextContinuationToken>"
        ));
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
        FileAction::Content(id) => FileAction::Content(*id),
        FileAction::Delete(id) => FileAction::Delete(*id),
        FileAction::List { purpose, max_pages } => FileAction::List {
            purpose: *purpose,
            max_pages: *max_pages,
        },
    }
}

async fn native_result(
    native: Native<'_, Probe>,
    fixture: &Fixture,
) -> Result<Output, DispatchError> {
    dispatch(
        Operation::<Probe, Probe>::Native(Box::new(native)),
        &Source::new(Probe::identity()),
        fixture,
        Images::default(),
    )
    .await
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
    let text = format!("{:?} {error:?}", case.caller);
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
        r#"{"max_tokens":3,"extra_body":{"bedrock_tags":[{"key":"env","value":"prod"}]}}"#,
        &["max_tokens"],
    );
    let deployment = raw_params(&trusted_fields()).unwrap();
    let secrets = SecretLookup::environment_only();
    let original = OriginalBatchRequest {
        input_file_id: INPUT_ID.to_owned(),
        endpoint: "/v1/chat/completions".to_owned(),
        completion_window: "24h".to_owned(),
        metadata: Json::Object(IndexMap::new()),
    };
    let native = Native::Create(
        prepared,
        CreateInputs {
            input_file_id: Some(INPUT_ID),
            completion_window: Some("24h"),
            deployment_params: &deployment,
            environment: &setup.environment,
            secrets: &secrets,
            job_prefix: None,
            unique_id: "11111111",
            region_inputs: RegionInputs::default(),
            now: now(),
            original: Box::new(original),
            clock: &|| 1_704_067_200,
        },
    );
    let fixture = fixture(200, r#"{"jobArn":"prefixed-model","status":"InProgress"}"#);
    let Output::Created(batch) = native_result(native, &fixture).await.unwrap() else {
        panic!("expected created batch")
    };
    assert_eq!(batch.id, "prefixed-model");
    let sent = only(&fixture);
    let body = str::from_utf8(&sent.body).unwrap();
    assert!(body.contains(r#""modelId": "amazon.titan-embed-text-v2:0""#));
    assert!(!body.contains("bedrock/amazon"));
    assert!(body.contains(r#""tags": [{"key": "env", "value": "prod"}]"#));
}

#[tokio::test]
async fn upload_composition_uses_resolved_model_and_mapped_parameters() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        r#"{"extra_body":{"s3_region_name":"eu-west-1"}}"#,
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
    let context = BatchRecordContext {
        aliases: &setup.environment,
        families: &Probe,
        lookup: &Probe,
        resolution: &resolution,
    };
    let native = Native::Upload(
        prepared,
        UploadInputs {
            file: Some(&file),
            purpose: Some(CreatePurpose::Batch),
            litellm_params: &mut fields,
            environment: &setup.environment,
            secrets: &secrets,
            region_inputs: RegionInputs::default(),
            id: UUID,
            now: now(),
            context,
            created: 1_704_067_200,
        },
    );
    let fixture = fixture(200, "");
    let Output::Uploaded(uploaded) = native_result(native, &fixture).await.unwrap() else {
        panic!("expected uploaded file")
    };
    assert_eq!(uploaded.id, INPUT_ID);
    assert_upload_destination(&fixture);
}

fn assert_upload_destination(fixture: &Fixture) {
    let sent = only(fixture);
    assert!(
        sent.url
            .starts_with("https://s3.eu-west-1.amazonaws.com/store/base/")
    );
    assert!(
        header(&sent.headers, "authorization")
            .unwrap()
            .contains("Credential=AKIDEXAMPLE/")
    );
}

#[tokio::test]
async fn upload_rejects_request_supplied_endpoint_override() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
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
    let context = BatchRecordContext {
        aliases: &setup.environment,
        families: &Probe,
        lookup: &Probe,
        resolution: &resolution,
    };
    let native = Native::Upload(
        prepared,
        UploadInputs {
            file: Some(&file),
            purpose: Some(CreatePurpose::Batch),
            litellm_params: &mut fields,
            environment: &setup.environment,
            secrets: &secrets,
            region_inputs: RegionInputs::default(),
            id: UUID,
            now: now(),
            context,
            created: 1_704_067_200,
        },
    );
    let fixture = fixture(200, "");
    let error = native_result(native, &fixture).await.unwrap_err();
    assert!(
        matches!(&error, DispatchError::Native(inner) if matches!(inner.as_ref(), NativeError::EndpointOverride))
    );
    assert!(fixture.sent().is_empty());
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
