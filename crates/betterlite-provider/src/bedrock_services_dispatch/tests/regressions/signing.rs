#![cfg(test)]

use super::{
    Context, DispatchError, Fixture, MODEL, NativeError, Output, Probe, RECORD, RecordingSource,
    Source, UploadEnv, create_native, fixture, native_result, only, prepared, storage_fields,
    trusted_fields, upload_file, upload_native,
};
use betterlite_bedrock::{
    batch_call::transport::header,
    batch_create::BatchCreateError,
    request_policy::{Params, aws_params::raw_params},
    signing::target::RegionInputs,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;
use std::str::from_utf8;

fn without_region() -> Params {
    let mut fields = trusted_fields();
    assert!(fields.shift_remove("aws_region_name").is_some());
    fields
}

async fn upload(
    parameters: &str,
    service: &Fixture,
    mut fields: Params,
) -> Result<Output, DispatchError> {
    let setup = Context::default();
    let prepared = prepared(&setup, MODEL, parameters, &[]);
    let secrets = SecretLookup::environment_only();
    let file = upload_file(RECORD);
    let resolution = setup.resolution();
    let native = upload_native(
        prepared,
        &file,
        &mut fields,
        UploadEnv(&secrets, &resolution),
        RegionInputs::default(),
    );
    let source = Source::new(Probe::identity());
    native_result(native, &source, service).await
}

#[rstest]
#[case::top_level(r#"{"s3_encryption_key_id":"kms-key-1"}"#, Some("kms-key-1"))]
#[case::nested(r#"{"extra_body":{"s3_encryption_key_id":"nested"}}"#, None)]
#[case::null_top_level(
    r#"{"extra_body":{"s3_encryption_key_id":"nested"},"s3_encryption_key_id":null}"#,
    None
)]
#[case::both(
    r#"{"s3_encryption_key_id":"top","extra_body":{"s3_encryption_key_id":"nested"}}"#,
    Some("top")
)]
#[tokio::test]
async fn upload_forwards_supported_kms_settings(#[case] input: &str, #[case] key: Option<&str>) {
    let service = fixture(200, "");
    upload(input, &service, trusted_fields()).await.unwrap();
    let request = only(&service);
    assert_eq!(
        header(&request.headers, "x-amz-server-side-encryption"),
        key.map(|_| "aws:kms")
    );
    assert_eq!(
        header(
            &request.headers,
            "x-amz-server-side-encryption-aws-kms-key-id"
        ),
        key
    );
}

#[rstest]
#[case::explicit(r#"{"s3_region_name":"eu-west-1"}"#, trusted_fields(), "eu-west-1")]
#[case::nested(
    r#"{"extra_body":{"s3_region_name":"eu-west-1"}}"#,
    trusted_fields(),
    "us-east-1"
)]
#[case::request_aws(r#"{"aws_region_name":"eu-west-1"}"#, without_region(), "eu-west-1")]
#[case::deployment_aws(r#"{"aws_region_name":"eu-west-1"}"#, trusted_fields(), "us-east-1")]
#[case::s3_over_aws(
    r#"{"aws_region_name":"eu-west-1","s3_region_name":"ap-south-1"}"#,
    without_region(),
    "ap-south-1"
)]
#[case::nested_aws(
    r#"{"extra_body":{"aws_region_name":"eu-west-1"}}"#,
    without_region(),
    "us-west-2"
)]
#[tokio::test]
async fn upload_region_selects_host_and_signature(
    #[case] input: &str,
    #[case] fields: Params,
    #[case] region: &str,
) {
    let service = fixture(200, "");
    upload(input, &service, fields).await.unwrap();
    let sent = only(&service);
    assert_eq!(sent.method, "PUT");
    assert!(
        sent.url
            .starts_with(&format!("https://s3.{region}.amazonaws.com/store/base/"))
    );
    assert!(
        header(&sent.headers, "authorization")
            .unwrap()
            .contains(&format!("/{region}/s3/aws4_request"))
    );
}

#[rstest]
#[case::unknown_aws(r#"{"aws_unknown_option":"bad"}"#, "aws_unknown_option")]
#[case::nested_unknown(r#"{"extra_body":{"aws_unknown_option":"bad"}}"#, "aws_unknown_option")]
#[case::invalid_region(r#"{"s3_region_name":"eu-west-1.example/path"}"#, "s3_region_name")]
#[case::non_text_region(r#"{"s3_region_name":5}"#, "s3_region_name")]
#[case::empty_region(r#"{"s3_region_name":""}"#, "s3_region_name")]
#[case::invalid_aws_region(r#"{"aws_region_name":"eu-west-1.example/path"}"#, "aws_region_name")]
#[case::non_text_aws_region(r#"{"aws_region_name":5}"#, "aws_region_name")]
#[case::empty_aws_region(r#"{"aws_region_name":""}"#, "aws_region_name")]
#[case::runtime_endpoint(
    r#"{"aws_bedrock_runtime_endpoint":"https://untrusted.example"}"#,
    "aws_bedrock_runtime_endpoint"
)]
#[tokio::test]
async fn upload_rejects_unsupported_mapped_settings_by_name(
    #[case] input: &str,
    #[case] field: &str,
) {
    let service = fixture(200, "");
    let error = upload(input, &service, trusted_fields()).await.unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Native(native_error)
            if matches!(native_error.as_ref(), NativeError::UnsupportedParameter { name } if name == field)
    ));
    assert!(service.sent().is_empty());
}

#[tokio::test]
async fn upload_rejects_non_text_supported_settings() {
    let service = fixture(200, "");
    let error = upload(r#"{"s3_encryption_key_id":7}"#, &service, trusted_fields())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Native(native_error)
            if matches!(native_error.as_ref(), NativeError::UnsupportedParameter { name } if name == "s3_encryption_key_id")
    ));
    assert!(service.sent().is_empty());
}

#[rstest]
#[case::nested(r#"{"extra_body":{"aws_region_name":"eu-west-1"}}"#, "us-east-1")]
#[case::top_level(r#"{"aws_region_name":"eu-west-1"}"#, "eu-west-1")]
#[case::both(
    r#"{"aws_region_name":"eu-west-1","extra_body":{"aws_region_name":"ap-south-1"}}"#,
    "eu-west-1"
)]
#[case::null_top_level(
    r#"{"aws_region_name":null,"extra_body":{"aws_region_name":"eu-west-1"}}"#,
    "us-east-1"
)]
#[tokio::test]
async fn batch_region_uses_only_top_level_overrides(#[case] input: &str, #[case] region: &str) {
    let mut setup = Context::default();
    setup
        .environment
        .insert("AWS_REGION".to_owned(), "us-east-1".to_owned());
    let region_inputs = RegionInputs {
        environment_region_name: None,
        environment_region: setup.environment.get("AWS_REGION").map(String::as_str),
        session_region: None,
    };
    let deployment = raw_params(&without_region()).unwrap();
    let secrets = SecretLookup::environment_only();
    let native = create_native(
        prepared(&setup, MODEL, input, &[]),
        &deployment,
        &setup.environment,
        &secrets,
        region_inputs,
    );
    let service = fixture(200, r#"{"jobArn":"region-job","status":"InProgress"}"#);
    let source = RecordingSource::default();
    native_result(native, &source, &service).await.unwrap();
    let sent = only(&service);
    assert_eq!(sent.method, "POST");
    assert_eq!(
        sent.url,
        format!("https://bedrock.{region}.amazonaws.com/model-invocation-job")
    );
    assert!(
        header(&sent.headers, "authorization")
            .unwrap()
            .contains(&format!("/{region}/bedrock/aws4_request"))
    );
}

#[tokio::test]
async fn batch_request_profile_cannot_select_ambient_credentials() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"aws_batch_role_arn":"arn:aws:iam::111:role/job","extra_body":{"aws_profile_name":"untrusted-profile","aws_role_name":"untrusted-role"}}"#,
        &[],
    );
    let deployment = raw_params(&storage_fields()).unwrap();
    let secrets = SecretLookup::environment_only();
    let native = create_native(
        prepared,
        &deployment,
        &setup.environment,
        &secrets,
        RegionInputs::default(),
    );
    let service = fixture(200, r#"{"jobArn":"ambient-job","status":"InProgress"}"#);
    let source = RecordingSource::default();
    native_result(native, &source, &service).await.unwrap();
    let request = only(&service);
    let body = from_utf8(&request.body).unwrap();
    assert!(body.contains(r#""roleArn": "arn:aws:iam::111:role/job""#));
    assert_eq!(
        source.calls(),
        vec![(None, None, None, "us-east-1".to_owned())]
    );
}

#[tokio::test]
async fn extra_body_cannot_select_batch_role() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"aws_batch_role_arn":"arn:aws:iam::111:role/nested"}}"#,
        &[],
    );
    let deployment = raw_params(&storage_fields()).unwrap();
    let secrets = SecretLookup::environment_only();
    let native = create_native(
        prepared,
        &deployment,
        &setup.environment,
        &secrets,
        RegionInputs::default(),
    );
    let service = Fixture::default();
    let source = RecordingSource::default();
    let error = native_result(native, &source, &service).await.unwrap_err();
    assert!(matches!(
        error, DispatchError::Native(native_error)
            if matches!(native_error.as_ref(), NativeError::Create(BatchCreateError::RoleArnRequired))
    ));
    assert!(source.calls().is_empty());
    assert!(service.sent().is_empty());
}
