#![cfg(test)]

use std::sync::Arc;

use betterlite_models::decisions::Json;
use secrecy::SecretString;

use crate::aws_credentials::tests::{NoAwsCredentials, RecordingAwsCredentials};
use crate::aws_credentials::{AwsCredentials, CredentialRequest};
use crate::s3_transport::signing::{Credentials, StaticCredentials};
use crate::sqs_logging::tests::support::{FixedClock, RecordingDelivery, fixed_time, payload};

use super::{DynamoClient as _, HttpDynamoClient, PutItemError};
use crate::legacy_dynamodb::projection;

const ENDPOINT: &str = "https://dynamodb.us-east-1.amazonaws.com/";

fn port(access_key_id: &str, secret_access_key: &str) -> Arc<dyn AwsCredentials> {
    Arc::new(StaticCredentials {
        credentials: Credentials {
            access_key_id: SecretString::from(access_key_id),
            secret_access_key: SecretString::from(secret_access_key),
            session_token: None,
        },
    })
}

fn client_with(
    delivery: RecordingDelivery,
    aws: Arc<dyn AwsCredentials>,
    region: &str,
) -> HttpDynamoClient<RecordingDelivery> {
    HttpDynamoClient {
        delivery,
        aws,
        request: CredentialRequest::DefaultChain {
            keys: None,
            region: Some(region.to_owned()),
        },
        clock: Arc::new(FixedClock(fixed_time())),
        endpoint: ENDPOINT.to_owned(),
        region: region.to_owned(),
    }
}

fn client(delivery: RecordingDelivery) -> HttpDynamoClient<RecordingDelivery> {
    client_with(delivery, port("access", "secret"), "us-east-1")
}

fn entry<'item>(item: &'item Json, name: &str) -> &'item Json {
    let Json::Object(fields) = item else {
        panic!("the body is an object");
    };
    fields.get(name).expect("the field is present")
}

#[tokio::test]
async fn posts_a_signed_put_item() {
    let delivery = RecordingDelivery::delivering();
    let records = Arc::clone(&delivery.records);
    let client = client(delivery);
    let record = projection::item(&payload()).expect("the item builds");
    client
        .put_item("logs", &record)
        .await
        .expect("the put succeeds");
    let recorded = records.snapshot();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].url, ENDPOINT);
    assert_eq!(
        recorded[0].headers["content-type"],
        "application/x-amz-json-1.0"
    );
    assert_eq!(
        recorded[0].headers["x-amz-target"],
        "DynamoDB_20120810.PutItem"
    );
    assert!(recorded[0].headers.contains_key("authorization"));
    let body = serde_json::from_slice::<Json>(&recorded[0].body).expect("the body is JSON");
    assert_eq!(entry(&body, "TableName"), &Json::Text("logs".to_owned()));
    let item = entry(&body, "Item");
    let id = entry(item, "id");
    let value = entry(id, "S");
    assert_eq!(value, &Json::Text("sqs-health-check".to_owned()));
}

#[tokio::test]
async fn signs_the_put_item_for_the_dynamodb_service_and_region() {
    let delivery = RecordingDelivery::delivering();
    let records = Arc::clone(&delivery.records);
    let client = client(delivery);
    let record = projection::item(&payload()).expect("the item builds");
    client
        .put_item("logs", &record)
        .await
        .expect("the put succeeds");
    let recorded = records.snapshot();
    let authorization = recorded[0].headers["authorization"]
        .to_str()
        .expect("the signature is text");
    assert!(authorization.starts_with(
        "AWS4-HMAC-SHA256 Credential=access/20260102/us-east-1/dynamodb/aws4_request"
    ));
}

#[tokio::test]
async fn missing_keys_ask_for_the_default_chain() {
    let recorded = Arc::new(RecordingAwsCredentials::default());
    let port: Arc<dyn AwsCredentials> = Arc::<RecordingAwsCredentials>::clone(&recorded);
    let client = client_with(RecordingDelivery::delivering(), port, "eu-west-1");
    let record = projection::item(&payload()).expect("the item builds");
    client
        .put_item("logs", &record)
        .await
        .expect("the put succeeds");
    let request = recorded.requests.lock().expect("the requests lock")[0].clone();
    let CredentialRequest::DefaultChain { keys, region } = &request else {
        panic!("the DynamoDB client asks for the default chain");
    };
    assert!(keys.is_none());
    assert_eq!(region.as_deref(), Some("eu-west-1"));
}

#[tokio::test]
async fn reports_a_rejected_status() {
    let client = client(RecordingDelivery::answering(400, ""));
    let record = projection::item(&payload()).expect("the item builds");
    let error = client
        .put_item("logs", &record)
        .await
        .expect_err("the answer is an error");
    assert!(matches!(error, PutItemError::Status { status: 400 }));
}

#[tokio::test]
async fn reports_a_transport_failure() {
    let client = client(RecordingDelivery::failing());
    let record = projection::item(&payload()).expect("the item builds");
    let error = client
        .put_item("logs", &record)
        .await
        .expect_err("the delivery fails");
    assert!(matches!(error, PutItemError::Delivery(_)));
}

#[tokio::test]
async fn reports_missing_credentials() {
    let client = client_with(
        RecordingDelivery::delivering(),
        Arc::new(NoAwsCredentials),
        "us-east-1",
    );
    let record = projection::item(&payload()).expect("the item builds");
    let error = client
        .put_item("logs", &record)
        .await
        .expect_err("no credentials are configured");
    assert!(matches!(error, PutItemError::Credentials(_)));
}

#[tokio::test]
async fn reports_an_unparsable_endpoint() {
    let mut client = client(RecordingDelivery::delivering());
    client.endpoint = "not a url".to_owned();
    let record = projection::item(&payload()).expect("the item builds");
    let error = client
        .put_item("logs", &record)
        .await
        .expect_err("the endpoint is invalid");
    assert!(matches!(error, PutItemError::Url(_)));
}
