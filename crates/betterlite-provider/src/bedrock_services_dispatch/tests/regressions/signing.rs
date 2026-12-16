#![cfg(test)]

use super::{
    Context, DispatchError, Fixture, MODEL, NativeError, Output, Probe, RECORD, RecordingSource,
    Source, UploadEnv, create_native, fixture, native_result, only, prepared, storage_fields,
    trusted_fields, upload_file, upload_native,
};
use betterlite_bedrock::{
    batch_call::transport::header, batch_create::BatchCreateError,
    request_policy::aws_params::raw_params, signing::target::RegionInputs,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;
use std::str::from_utf8;

async fn upload(parameters: &str, service: &Fixture) -> Result<Output, DispatchError> {
    let setup = Context::default();
    let prepared = prepared(&setup, MODEL, parameters, &[]);
    let mut fields = trusted_fields();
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
    upload(input, &service).await.unwrap();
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
#[case::explicit(r#"{"s3_region_name":"eu-west-1"}"#, "eu-west-1")]
#[case::nested(r#"{"extra_body":{"s3_region_name":"eu-west-1"}}"#, "us-east-1")]
#[tokio::test]
async fn upload_region_selects_host_and_signature(#[case] input: &str, #[case] region: &str) {
    let service = fixture(200, "");
    upload(input, &service).await.unwrap();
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
#[case::unsupported_aws_region(r#"{"aws_region_name":"eu-west-1"}"#, "aws_region_name")]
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
    let error = upload(input, &service).await.unwrap_err();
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
    let error = upload(r#"{"s3_encryption_key_id":7}"#, &service)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Native(native_error)
            if matches!(native_error.as_ref(), NativeError::UnsupportedParameter { name } if name == "s3_encryption_key_id")
    ));
    assert!(service.sent().is_empty());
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
