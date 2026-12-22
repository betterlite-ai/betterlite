#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_secret_managers::aws::client_init::AwsKeyManagementSettings;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyMap;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter as _;
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_read_dispatch::aws_http::AwsHttpTransport;
use betterlite_secret_managers::secret_read_dispatch::http_transport::{
    ExchangeFuture, HttpError, HttpExchange, HttpRequest, HttpResponse,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::AwsStoredKeyWriter;
use crate::credentials::chain::secret_manager::secret_manager_client;

#[derive(Debug, Clone)]
struct Sent {
    url: String,
    target: Option<String>,
    body: String,
}

struct RecordingExchange {
    replies: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
    sent: Mutex<Vec<Sent>>,
}

impl RecordingExchange {
    fn new(replies: Vec<Result<HttpResponse, HttpError>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(VecDeque::from(replies)),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn answer(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let target = request
            .headers
            .iter()
            .find(|(name, _)| *name == "x-amz-target")
            .map(|(_, value)| value.expose().to_owned());
        let body = request
            .body
            .as_ref()
            .map(|value| value.expose_secret().to_owned())
            .unwrap_or_default();
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Sent {
                url: request.url.clone(),
                target,
                body,
            });
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(Err(HttpError::Timeout))
    }

    fn sent(&self) -> Vec<Sent> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl HttpExchange for RecordingExchange {
    fn send(&self, request: HttpRequest) -> ExchangeFuture<'_> {
        Box::pin(ready(self.answer(request)))
    }

    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.answer(request)
    }
}

fn reply(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        body: body.as_bytes().to_vec(),
    }
}

fn writer_with<Exchange>(exchange: Arc<Exchange>) -> AwsStoredKeyWriter
where
    Exchange: HttpExchange + 'static,
{
    let environment = BTreeMap::from([
        ("AWS_REGION_NAME".to_owned(), "us-east-1".to_owned()),
        ("AWS_ACCESS_KEY_ID".to_owned(), "AKIDEXAMPLE".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "secret".to_owned()),
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
    ]);
    let settings = AwsKeyManagementSettings::default();
    let mut client = secret_manager_client(&environment, &settings).unwrap();
    let transport: Arc<dyn HttpExchange> = exchange;
    client.dependencies.transport = Arc::new(AwsHttpTransport {
        exchange: transport,
    });
    AwsStoredKeyWriter(Arc::new(client))
}

fn region_params() -> StoredKeyMap {
    serde_json::from_str(r#"{"aws_region_name":"eu-west-1"}"#).unwrap()
}

async fn write_alias(writer: &AwsStoredKeyWriter, params: &StoredKeyMap) -> StoredKeyMap {
    let value = SecretString::from("sk-stored");
    writer
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias",
            secret_value: &value,
            description: Some("desc"),
            options: SecretOptions {
                optional_params: Some(params),
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap()
}

async fn read_alias(writer: &AwsStoredKeyWriter, params: &StoredKeyMap) -> SecretString {
    writer
        .async_read_secret(
            "litellm/alias",
            SecretOptions {
                optional_params: Some(params),
                timeout: None,
            },
        )
        .await
        .unwrap()
        .unwrap()
}

async fn delete_alias(writer: &AwsStoredKeyWriter, params: &StoredKeyMap) -> StoredKeyMap {
    writer
        .async_delete_secret(
            "litellm/alias",
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: SecretOptions {
                    optional_params: Some(params),
                    timeout: None,
                },
            },
        )
        .await
        .unwrap()
}

fn assert_sent_requests(exchange: &RecordingExchange) {
    let sent = exchange.sent();
    let targets: Vec<&str> = sent
        .iter()
        .map(|entry| entry.target.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(
        targets,
        [
            "secretsmanager.CreateSecret",
            "secretsmanager.GetSecretValue",
            "secretsmanager.DeleteSecret",
        ]
    );
    assert!(
        sent.iter()
            .all(|entry| entry.url == "https://secretsmanager.eu-west-1.amazonaws.com")
    );
    assert!(sent[0].body.contains("\"Name\":\"litellm/alias\""));
    assert!(sent[0].body.contains("\"SecretString\":\"sk-stored\""));
    assert!(sent[0].body.contains("\"Description\":\"desc\""));
    assert_eq!(sent[1].body, r#"{"SecretId":"litellm/alias"}"#);
    assert!(sent[2].body.contains("\"RecoveryWindowInDays\":7"));
}

#[tokio::test]
async fn stored_keys_writer_sends_create_read_and_delete_with_team_params() {
    let exchange = RecordingExchange::new(vec![
        Ok(reply(
            200,
            r#"{"ARN":"arn:one","Name":"litellm/alias","VersionId":"v1"}"#,
        )),
        Ok(reply(200, r#"{"SecretString":"sk-stored"}"#)),
        Ok(reply(200, r#"{"ARN":"arn:one","DeletionDate":1}"#)),
    ]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let written = write_alias(&writer, &params).await;
    assert_eq!(
        written.get("Name").and_then(|value| value.as_str()),
        Some("litellm/alias")
    );
    let read = read_alias(&writer, &params).await;
    assert_eq!(read.expose_secret(), "sk-stored");
    let outcome = delete_alias(&writer, &params).await;
    assert_eq!(
        outcome.get("ARN").and_then(|value| value.as_str()),
        Some("arn:one")
    );
    assert_sent_requests(&exchange);
}

#[tokio::test]
async fn stored_keys_writer_maps_transport_failure_to_aws_error() {
    let exchange = RecordingExchange::new(vec![Err(HttpError::Timeout)]);
    let writer = writer_with(Arc::clone(&exchange));
    let value = SecretString::from("sk-stored");
    let error = writer
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias",
            secret_value: &value,
            description: None,
            options: SecretOptions {
                optional_params: None,
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StoredKeyError::Aws(_)));
    assert_eq!(exchange.sent().len(), 1);
}
