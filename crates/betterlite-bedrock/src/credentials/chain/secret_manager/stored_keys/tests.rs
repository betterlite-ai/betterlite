#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_secret_managers::aws::client_init::AwsKeyManagementSettings;
use betterlite_secret_managers::secret_contracts::RotationError;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretWrite,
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
            .map(|value| value.expose_secret().to_owned())
            .unwrap_or_default();
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Sent {
                url: request.url,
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

#[tokio::test]
async fn stored_keys_writer_sends_create_with_team_params() {
    let exchange = RecordingExchange::new(vec![Ok(reply(
        200,
        r#"{"ARN":"arn:one","Name":"litellm/alias","VersionId":"v1"}"#,
    ))]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let value = SecretString::from("sk-stored");
    let written = writer
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias",
            secret_value: &value,
            description: Some("desc"),
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap();
    assert_eq!(
        written.get("Name").and_then(|field| field.as_str()),
        Some("litellm/alias")
    );
    let sent = exchange.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].target.as_deref(),
        Some("secretsmanager.CreateSecret")
    );
    assert_eq!(
        sent[0].url,
        "https://secretsmanager.eu-west-1.amazonaws.com"
    );
    assert!(sent[0].body.contains("\"Name\":\"litellm/alias\""));
    assert!(sent[0].body.contains("\"SecretString\":\"sk-stored\""));
    assert!(sent[0].body.contains("\"Description\":\"desc\""));
}

#[tokio::test]
async fn stored_keys_writer_sends_read_with_team_params() {
    let exchange = RecordingExchange::new(vec![Ok(reply(200, r#"{"SecretString":"sk-stored"}"#))]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let read = writer
        .async_read_secret(
            "litellm/alias",
            SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.expose_secret(), "sk-stored");
    let sent = exchange.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].target.as_deref(),
        Some("secretsmanager.GetSecretValue")
    );
    assert_eq!(
        sent[0].url,
        "https://secretsmanager.eu-west-1.amazonaws.com"
    );
    assert_eq!(sent[0].body, r#"{"SecretId":"litellm/alias"}"#);
}

#[tokio::test]
async fn stored_keys_writer_sends_delete_with_team_params() {
    let exchange = RecordingExchange::new(vec![Ok(reply(
        200,
        r#"{"ARN":"arn:one","DeletionDate":1}"#,
    ))]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let outcome = writer
        .async_delete_secret(
            "litellm/alias",
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: SecretOptions {
                    optional_params: Some(&params),
                    timeout: None,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome.get("ARN").and_then(|field| field.as_str()),
        Some("arn:one")
    );
    let sent = exchange.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].target.as_deref(),
        Some("secretsmanager.DeleteSecret")
    );
    assert_eq!(
        sent[0].url,
        "https://secretsmanager.eu-west-1.amazonaws.com"
    );
    assert!(sent[0].body.contains("\"RecoveryWindowInDays\":7"));
}

#[tokio::test]
async fn stored_keys_writer_rejects_rotation_when_current_secret_is_missing() {
    let exchange = RecordingExchange::new(vec![Err(HttpError::Timeout)]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let value = SecretString::from("new-value");
    let result = writer
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        })
        .await;
    assert!(matches!(result, Err(RotationError::CurrentSecretNotFound)));
    assert_eq!(exchange.sent().len(), 1);
}

#[tokio::test]
async fn stored_keys_writer_rotates_same_name_with_team_params() {
    let exchange = RecordingExchange::new(vec![Ok(reply(200, r#"{"VersionId":"v2"}"#))]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let value = SecretString::from("new-value");
    let outcome = writer
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/key",
            new_secret_name: "litellm/key",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(
        outcome.get("VersionId").and_then(|field| field.as_str()),
        Some("v2")
    );
    let sent = exchange.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].target.as_deref(),
        Some("secretsmanager.PutSecretValue")
    );
    assert_eq!(
        sent[0].url,
        "https://secretsmanager.eu-west-1.amazonaws.com"
    );
    assert!(sent[0].body.contains("\"SecretId\":\"litellm/key\""));
    assert!(sent[0].body.contains("\"SecretString\":\"new-value\""));
}

#[tokio::test]
async fn stored_keys_writer_maps_same_name_rotation_failure_to_aws_error() {
    let exchange = RecordingExchange::new(vec![Err(HttpError::Timeout)]);
    let writer = writer_with(Arc::clone(&exchange));
    let value = SecretString::from("new-value");
    let result = writer
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/key",
            new_secret_name: "litellm/key",
            new_secret_value: &value,
            options: SecretOptions::default(),
        })
        .await;
    assert!(matches!(
        result,
        Err(RotationError::Operation {
            source: StoredKeyError::Aws(_)
        })
    ));
    assert_eq!(exchange.sent().len(), 1);
}

#[tokio::test]
async fn stored_keys_writer_rotates_to_new_name_with_team_params() {
    let exchange = RecordingExchange::new(vec![
        Ok(reply(200, r#"{"SecretString":"old-value"}"#)),
        Ok(reply(200, r#"{"ARN":"arn:new"}"#)),
        Ok(reply(200, r#"{"SecretString":"new-value"}"#)),
        Ok(reply(200, r#"{"ARN":"arn:old","DeletionDate":1}"#)),
    ]);
    let writer = writer_with(Arc::clone(&exchange));
    let params = region_params();
    let value = SecretString::from("new-value");
    let outcome = writer
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(
        outcome.get("ARN").and_then(|field| field.as_str()),
        Some("arn:new")
    );
    let sent = exchange.sent();
    assert_eq!(sent.len(), 4);
    assert!(
        sent.iter()
            .all(|entry| entry.url == "https://secretsmanager.eu-west-1.amazonaws.com")
    );
    assert_eq!(
        sent[1].target.as_deref(),
        Some("secretsmanager.CreateSecret")
    );
    assert!(sent[1].body.contains("\"Name\":\"litellm/new\""));
    assert!(sent[1].body.contains("\"SecretString\":\"new-value\""));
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
