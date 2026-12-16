#![cfg(test)]

use super::{
    Action, Context, DispatchError, MODEL, NativeError, Probe, RECORD, RecordingSource, Source,
    UploadEnv, create_native, fixture, native_result, only, prepared, trusted_fields, upload_file,
    upload_native,
};
use crate::bedrock_services_dispatch::PrepareError;
use betterlite_bedrock::{
    batch_call::transport::header,
    request_policy::{Params, RequestValue, aws_params::raw_params},
    signing::target::RegionInputs,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use std::str::from_utf8;

#[tokio::test]
async fn upload_forwards_supported_kms_settings() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"s3_encryption_key_id":"kms-key-1"}}"#,
        &[],
    );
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
    let fixture = fixture(200, "");
    let source = Source::new(Probe::identity());
    native_result(native, &source, &fixture).await.unwrap();
    let request = only(&fixture);
    assert_eq!(
        header(&request.headers, "x-amz-server-side-encryption"),
        Some("aws:kms")
    );
    assert_eq!(
        header(
            &request.headers,
            "x-amz-server-side-encryption-aws-kms-key-id"
        ),
        Some("kms-key-1")
    );
}

#[tokio::test]
async fn upload_rejects_unsupported_mapped_settings_by_name() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"s3_region_name":"eu-west-1"}}"#,
        &[],
    );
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
    let fixture = fixture(200, "");
    let source = Source::new(Probe::identity());
    let error = native_result(native, &source, &fixture).await.unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Native(native_error)
            if matches!(native_error.as_ref(), NativeError::UnsupportedParameter { name } if name == "s3_region_name")
    ));
    assert!(fixture.sent().is_empty());
}

#[tokio::test]
async fn upload_rejects_non_text_supported_settings() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"s3_encryption_key_id":7}}"#,
        &[],
    );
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
    let fixture = fixture(200, "");
    let source = Source::new(Probe::identity());
    let error = native_result(native, &source, &fixture).await.unwrap_err();
    assert!(matches!(
        error,
        DispatchError::Native(native_error)
            if matches!(native_error.as_ref(), NativeError::UnsupportedParameter { name } if name == "s3_encryption_key_id")
    ));
    assert!(fixture.sent().is_empty());
}

#[tokio::test]
async fn batch_request_profile_cannot_select_ambient_credentials() {
    let setup = Context::default();
    let prepared = prepared(
        &setup,
        MODEL,
        r#"{"extra_body":{"aws_profile_name":"untrusted-profile"}}"#,
        &[],
    );
    let deployment = raw_params(&Params::from([
        (
            "aws_region_name".to_owned(),
            RequestValue::Text("us-east-1".to_owned()),
        ),
        (
            "s3_output_bucket_name".to_owned(),
            RequestValue::Text("export".to_owned()),
        ),
        (
            "aws_batch_role_arn".to_owned(),
            RequestValue::Text("arn:aws:iam::111:role/batch".to_owned()),
        ),
    ]))
    .unwrap();
    let secrets = SecretLookup::environment_only();
    let native = create_native(
        prepared,
        &deployment,
        &setup.environment,
        &secrets,
        RegionInputs::default(),
    );
    let fixture = fixture(200, r#"{"jobArn":"ambient-job","status":"InProgress"}"#);
    let source = RecordingSource::default();
    native_result(native, &source, &fixture).await.unwrap();
    assert_eq!(
        source.calls(),
        vec![(None, None, None, "us-east-1".to_owned())]
    );
}

#[tokio::test]
async fn responses_uses_resolved_api_base_and_bearer_key() {
    let fixture = fixture(200, "{}");
    let action = Action::Images {
        url: "https://images.example/file.png".to_owned(),
        data: Some("data:image/png;base64,QQ==".to_owned()),
        batch: false,
        api_base: Some("https://resolved.example/openai/v1/responses".to_owned()),
        api_key: Some("resolved-key".to_owned()),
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
        api_key: Some("resolved-key".to_owned()),
        leaf_api_base: None,
        leaf_api_key: Some("different-key".to_owned()),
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
