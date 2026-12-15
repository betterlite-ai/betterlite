#![cfg(test)]

mod families;
mod realtime;

use super::fixtures::{Action, Fixture, Images, Job, Probe, Reply};
use super::{
    BedrockServicesResult as Output, DispatchError, Operation, dispatch, native::NativeError,
};
use crate::{
    bedrock_dispatch::tests::execution::deployment,
    bedrock_other_dispatch::test_support::source::Source,
};
use betterlite_bedrock::batch_call::transport::ControlPlaneRequest;
use betterlite_bedrock::{
    batch_call::transport::header, file_content::FileContentError, s3_listing::S3ListingError,
};
use betterlite_openai::batches::records::BatchStatus;
use rstest::rstest;
use std::str;

const INPUT_ID: &str = "s3://store/base/litellm-bedrock-files-amazon.titan-embed-text-v2-0-11111111-2222-4333-8444-555555555555.jsonl";
const JOB: &str = "arn:aws:bedrock:us-east-1:123456789012:model-invocation-job/job123";
const RECORD: &str = r#"{"custom_id":"row","url":"/v1/embeddings","body":{"model":"amazon.titan-embed-text-v2:0","input":"hello"}}"#;

async fn invoke(operation: Operation<'_, Probe, Probe>) -> Result<Output, DispatchError> {
    dispatch(
        operation,
        &Source::new(Probe::identity()),
        &Fixture::default(),
        Images::default(),
    )
    .await
}

impl Fixture {
    fn only(&self) -> ControlPlaneRequest {
        let mut sent = self.sent();
        assert_eq!(sent.len(), 1);
        sent.pop().unwrap()
    }
}
const COMPLETED: &str = r#"{"status":"Completed","inputDataConfig":{"s3InputDataConfig":{"s3Uri":"s3://store/base/in.jsonl"}},"outputDataConfig":{"s3OutputDataConfig":{"s3Uri":"s3://store/out/"}}}"#;
const PAGE: &str = "<ListBucketResult><Contents><Key>base/litellm-bedrock-files-test.jsonl</Key><Size>12</Size></Contents><NextContinuationToken>a +/</NextContinuationToken></ListBucketResult>";

#[rstest]
#[case::files_upload_read(upload())]
#[case::files_list_delete(list_delete())]
#[case::batch_create(create())]
#[case::batch_retrieve_list_cancel(lifecycle())]
#[case::installed_service_families(families::installed())]
#[case::native_s3_is_not_managed(native())]
#[tokio::test]
async fn bedrock_services_dispatch_cases<F: Future<Output = ()>>(#[case] exercise: F) {
    exercise.await;
}

fn fixture(status: u16, body: &str) -> Fixture {
    let reply = Reply {
        status,
        body: body.to_owned(),
    };
    Fixture::new(&[reply])
}

async fn upload() {
    let put = fixture(200, "");
    let Output::Uploaded(file) = put
        .execute(&Action::Upload(RECORD.to_owned()))
        .await
        .unwrap()
    else {
        panic!("expected metadata")
    };
    let sent = put.only();
    assert_eq!(sent.method, "PUT");
    assert_eq!(file.id, INPUT_ID);
    assert_eq!(file.bytes, i64::try_from(sent.body.len()).unwrap());
    assert_eq!(file.created_at, 1_704_067_200);
    assert!(
        sent.url
            .starts_with("https://s3.us-east-1.amazonaws.com/store/base/")
    );
    assert!(
        header(&sent.headers, "Authorization")
            .unwrap()
            .contains("Credential=AKIDEXAMPLE/")
    );
    assert_eq!(
        str::from_utf8(&sent.body).unwrap(),
        r#"{"recordId": "row", "modelInput": {"inputText": "hello"}}"#
    );
    read(file.id, &sent.url).await;
}
async fn read(id: String, url: &str) {
    let get = fixture(200, "hello\0world");
    let Output::Content(binary) = get.execute(&Action::Content(id.clone())).await.unwrap() else {
        panic!("expected content")
    };
    assert_eq!(get.only().url, url);
    assert_eq!(binary.response.body, b"hello\0world");
    assert_eq!(binary.response.request.method, "GET");
    let denied = fixture(403, "denied");
    assert!(matches!(denied.execute(&Action::Content(id)).await,
        Err(DispatchError::Native(source)) if matches!(*source,NativeError::Content(FileContentError::Bedrock{status:403,..}))));
    let metadata = Fixture::default();
    assert!(matches!(metadata.execute(&Action::Metadata).await,
        Err(DispatchError::Native(source)) if matches!(*source,NativeError::Listing(S3ListingError::RetrievalUnsupported))));
    assert!(metadata.sent().is_empty());
}

async fn list_delete() {
    let pages = Fixture::new(&[
        Reply {
            status: 200,
            body: PAGE.to_owned(),
        },
        Reply {
            status: 200,
            body: "<ListBucketResult/>".to_owned(),
        },
    ]);
    let Output::Files(files) = pages.execute(&Action::List).await.unwrap() else {
        panic!("expected list")
    };
    let sent = pages.sent();
    let [first, next] = sent.as_slice() else {
        panic!("expected two pages")
    };
    assert_eq!(
        first.url,
        "https://s3.us-east-1.amazonaws.com/store/?list-type=2&prefix=base%2Flitellm-bedrock-files"
    );
    assert_eq!(
        next.url,
        format!("{}&continuation-token=a%20%2B%2F", first.url)
    );
    assert_ne!(
        header(&next.headers, "authorization"),
        header(&first.headers, "authorization")
    );
    assert_eq!(files.len(), 1);
    let file = files.first().unwrap();
    assert_eq!(file.bytes, 12);
    delete(&file.id).await;
    boundary::page_limit().await;
}
async fn delete(id: &str) {
    let remove = fixture(204, "");
    let settings = deployment();
    let chain = &settings.bedrock().unwrap().1.credentials;
    let Output::Deleted(deleted) = remove
        .execute_as(&Action::Delete(id.to_owned()), "delete-user", chain)
        .await
        .unwrap()
    else {
        panic!("expected deletion")
    };
    assert_eq!(deleted.id, id);
    assert!(deleted.deleted);
    let sent = remove.only();
    assert_eq!(sent.method, "DELETE");
    assert!(
        header(&sent.headers, "authorization")
            .unwrap()
            .contains("Credential=delete-user/")
    );
    let foreign = "s3://other/base/litellm-bedrock-files-test.jsonl".to_owned();
    let denied = Fixture::default();
    let error = denied
        .execute(&Action::Delete(foreign.clone()))
        .await
        .unwrap_err();
    assert!(
        matches!(error,DispatchError::Native(source) if matches!(*source,NativeError::Listing(ref cause) if cause.status_code()==Some(400)))
    );
    assert!(denied.execute(&Action::Content(foreign)).await.is_err());
    assert!(denied.sent().is_empty());
}

async fn create() {
    let call = fixture(200, r#"{"status":"InProgress","jobArn":"native-id"}"#);
    let Output::Created(batch) = call
        .execute(&Action::Create(INPUT_ID.to_owned()))
        .await
        .unwrap()
    else {
        panic!("expected batch")
    };
    let request = call.only();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.url,
        "https://bedrock.us-east-1.amazonaws.com/model-invocation-job"
    );
    let body = str::from_utf8(&request.body).unwrap();
    assert!(body.contains(INPUT_ID));
    assert!(body.contains("s3://export/litellm-batch-outputs/litellm-batch-11111111/"));
    assert!(body.contains("amazon.titan-embed-text-v2:0"));
    assert!(
        header(&request.headers, "authorization")
            .unwrap()
            .contains("/us-east-1/bedrock/aws4_request")
    );
    assert_eq!(batch.id, "native-id");
    assert_eq!(batch.input_file_id, INPUT_ID);
    assert_eq!(batch.status, BatchStatus::InProgress);
    assert_eq!(batch.in_progress_at, Some(1_704_067_200));
}

async fn lifecycle() {
    boundary::retrieve().await;
    boundary::embedding_status().await;
    let call = fixture(200, COMPLETED);
    let Output::Batch(batch) = call
        .execute(&Action::Job(Job::Status(JOB.to_owned())))
        .await
        .unwrap()
    else {
        panic!("expected status")
    };
    assert_eq!(batch.status, BatchStatus::Completed);
    assert_eq!(
        batch.output_file_id.as_deref(),
        Some("s3://store/out/job123/in.jsonl.out")
    );
    assert_eq!(batch.id, JOB);
    cancellation(call.only()).await;
}
async fn cancellation(expected: ControlPlaneRequest) {
    let cancel = Fixture::new(&[
        Reply {
            status: 200,
            body: String::new(),
        },
        Reply {
            status: 200,
            body: r#"{"status":"Stopping"}"#.to_owned(),
        },
    ]);
    let Output::Batch(current) = cancel
        .execute(&Action::Job(Job::Cancel(JOB.to_owned())))
        .await
        .unwrap()
    else {
        panic!("expected current status")
    };
    assert_eq!(current.status, BatchStatus::Cancelling);
    let sent = cancel.sent();
    let [stop, get] = sent.as_slice() else {
        panic!("expected stop and refresh")
    };
    assert_eq!(stop.method, "POST");
    assert_eq!(get.method, "GET");
    assert!(get.url.ends_with("%2Fjob123"));
    assert_eq!(stop.url, format!("{}/stop", get.url));
    assert_eq!(*get, expected);
    let unsupported = Fixture::default();
    assert!(
        matches!(unsupported.execute(&Action::ListBatches).await,Err(DispatchError::Native(source)) if matches!(*source,NativeError::ListUnsupported{status:400}))
    );
    assert!(unsupported.sent().is_empty());
}

async fn native() {
    let put = fixture(200, "");
    let Output::Uploaded(file) = put
        .execute(&Action::Upload(RECORD.to_owned()))
        .await
        .unwrap()
    else {
        panic!("no S3 object")
    };
    let create_job = fixture(200, r#"{"jobArn":"my-native-job"}"#);
    let Output::Created(job) = create_job
        .execute(&Action::Create(file.id.clone()))
        .await
        .unwrap()
    else {
        panic!("no native job")
    };
    assert_eq!(job.id, "my-native-job");
    assert_eq!(job.input_file_id, file.id);
    assert!(file.id.starts_with("s3://store/base/"));
    assert!(
        str::from_utf8(&create_job.only().body)
            .unwrap()
            .contains(&file.id)
    );
}

mod boundary;
