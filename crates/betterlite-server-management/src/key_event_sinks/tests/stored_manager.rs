use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretTags, SecretTimeout, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use betterlite_secret_managers::secret_contracts::stored_keys::{StoredKeyMap, StoredKeyWriter};
use betterlite_secret_managers::secret_contracts::{
    BaseSecretManager, RotationError, SecretFuture,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::support::object;
use crate::key_event_sinks::error::SinkError;
use crate::key_event_sinks::stored_manager::{
    StoredKeyManager, StoredKeyParams, StoredKeyParamsError,
};
use crate::key_event_sinks::team_params::TeamSecretSettings;

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Read {
        name: String,
        params: Option<StoredKeyMap>,
        timeout: Option<SecretTimeout>,
    },
    Write {
        name: String,
        value: String,
        description: Option<String>,
        tags: Option<SecretTags>,
        params: Option<StoredKeyMap>,
        timeout: Option<SecretTimeout>,
    },
    Delete {
        name: String,
        window: u32,
        params: Option<StoredKeyMap>,
        timeout: Option<SecretTimeout>,
    },
    Rotate {
        current: String,
        new: String,
        value: String,
        params: Option<StoredKeyMap>,
        timeout: Option<SecretTimeout>,
    },
}

struct RecordingWriter {
    calls: Arc<Mutex<Vec<Call>>>,
    response: StoredKeyMap,
    read_value: Option<SecretString>,
}

type ReadFuture<'borrowed> = SecretFuture<'borrowed, Option<SecretString>, StoredKeyError>;
type MapFuture<'borrowed> = SecretFuture<'borrowed, StoredKeyMap, StoredKeyError>;
type RotateFuture<'borrowed> = SecretFuture<'borrowed, StoredKeyMap, RotationError<StoredKeyError>>;

impl RecordingWriter {
    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn finished_read(&self, call: Call) -> ReadFuture<'_> {
        self.record(call);
        Box::pin(ready(Ok(self.read_value.clone())))
    }

    fn finished_map(&self, call: Call) -> MapFuture<'_> {
        self.record(call);
        Box::pin(ready(Ok(self.response.clone())))
    }

    fn finished_rotation(&self, call: Call) -> RotateFuture<'_> {
        self.record(call);
        Box::pin(ready(Ok(self.response.clone())))
    }
}

fn read_call(secret_name: &str, options: SecretOptions<'_, StoredKeyMap>) -> Call {
    Call::Read {
        name: secret_name.to_owned(),
        params: options.optional_params.cloned(),
        timeout: options.timeout,
    }
}

fn write_call(write: &SecretWrite<'_, StoredKeyMap>) -> Call {
    let name = write.secret_name.to_owned();
    let value = write.secret_value.expose_secret().to_owned();
    let description = write.description.map(str::to_owned);
    let tags = write.tags.cloned();
    Call::Write {
        name,
        value,
        description,
        tags,
        params: write.options.optional_params.cloned(),
        timeout: write.options.timeout,
    }
}

fn delete_call(secret_name: &str, options: &DeleteOptions<'_, StoredKeyMap>) -> Call {
    Call::Delete {
        name: secret_name.to_owned(),
        window: options.recovery_window_in_days,
        params: options.operation.optional_params.cloned(),
        timeout: options.operation.timeout,
    }
}

fn rotate_call(rotation: &SecretRotation<'_, StoredKeyMap>) -> Call {
    Call::Rotate {
        current: rotation.current_secret_name.to_owned(),
        new: rotation.new_secret_name.to_owned(),
        value: rotation.new_secret_value.expose_secret().to_owned(),
        params: rotation.options.optional_params.cloned(),
        timeout: rotation.options.timeout,
    }
}

impl StoredKeyWriter for RecordingWriter {
    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: SecretOptions<'borrowed, StoredKeyMap>,
    ) -> ReadFuture<'borrowed> {
        self.finished_read(read_call(secret_name, options))
    }

    fn async_write_secret<'borrowed>(
        &'borrowed self,
        write: SecretWrite<'borrowed, StoredKeyMap>,
    ) -> MapFuture<'borrowed> {
        self.finished_map(write_call(&write))
    }

    fn async_delete_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        options: DeleteOptions<'borrowed, StoredKeyMap>,
    ) -> MapFuture<'borrowed> {
        self.finished_map(delete_call(secret_name, &options))
    }

    fn async_rotate_secret<'borrowed>(
        &'borrowed self,
        rotation: SecretRotation<'borrowed, StoredKeyMap>,
    ) -> RotateFuture<'borrowed> {
        self.finished_rotation(rotate_call(&rotation))
    }
}

#[test]
fn stored_manager_team_settings_convert_to_the_writer_map() {
    let settings: TeamSecretSettings =
        object(r#"{"namespace":"team-ns","nested":{"count":2,"items":[true,null,"text"]}}"#);
    let params = StoredKeyParams::try_from(settings).unwrap();
    let expected: StoredKeyMap = serde_json::from_str(
        r#"{"namespace":"team-ns","nested":{"count":2,"items":[true,null,"text"]}}"#,
    )
    .unwrap();
    assert_eq!(params.0, expected);
}

#[test]
fn stored_manager_non_object_fails_as_params() {
    let Err(error) = StoredKeyParams::try_from(JsonData::String("not-an-object".to_owned())) else {
        panic!("a non-object secret manager setting must fail conversion");
    };
    assert!(matches!(&error, StoredKeyParamsError::NotObject));
    let failed: SinkError<StoredKeyManager> =
        SinkError::<StoredKeyManager>::Params { source: error };
    assert_eq!(
        failed.to_string(),
        "the team's secret_manager_settings do not fit the secret manager's parameters"
    );
}

struct Recorded {
    calls: Arc<Mutex<Vec<Call>>>,
    response: StoredKeyMap,
    params: StoredKeyParams,
    manager: StoredKeyManager,
}

fn recorded_manager() -> Recorded {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let response: StoredKeyMap = serde_json::from_str(r#"{"stored":true}"#).unwrap();
    let writer: Arc<dyn StoredKeyWriter> = Arc::new(RecordingWriter {
        calls: Arc::clone(&calls),
        response: response.clone(),
        read_value: Some(SecretString::from("sk-read")),
    });
    let manager = StoredKeyManager { writer };
    let params = StoredKeyParams::try_from(object(r#"{"region":"eu"}"#)).unwrap();
    Recorded {
        calls,
        response,
        params,
        manager,
    }
}

fn take_calls(calls: &Mutex<Vec<Call>>) -> Vec<Call> {
    calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

#[tokio::test]
async fn stored_manager_forwards_read() {
    let fixture = recorded_manager();
    let read = fixture
        .manager
        .async_read_secret(
            "litellm/alias",
            SecretOptions {
                optional_params: None,
                timeout: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.expose_secret(), "sk-read");
    assert_eq!(
        take_calls(&fixture.calls),
        [Call::Read {
            name: "litellm/alias".to_owned(),
            params: None,
            timeout: None,
        }]
    );
}

#[tokio::test]
async fn stored_manager_forwards_write() {
    let fixture = recorded_manager();
    let value = SecretString::from("sk-new");
    let tags = SecretTags::Mapping(BTreeMap::from([("team".to_owned(), "core".to_owned())]));
    let written = fixture
        .manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias",
            secret_value: &value,
            description: Some("desc"),
            options: SecretOptions {
                optional_params: Some(&fixture.params),
                timeout: None,
            },
            tags: Some(&tags),
        })
        .await
        .unwrap();
    assert_eq!(written, fixture.response);
    assert_eq!(
        take_calls(&fixture.calls),
        [Call::Write {
            name: "litellm/alias".to_owned(),
            value: "sk-new".to_owned(),
            description: Some("desc".to_owned()),
            tags: Some(tags),
            params: Some(fixture.params.0.clone()),
            timeout: None,
        }]
    );
}

#[tokio::test]
async fn stored_manager_forwards_delete() {
    let fixture = recorded_manager();
    let timeout = SecretTimeout::Total(Duration::from_secs(4));
    let deleted = fixture
        .manager
        .async_delete_secret(
            "litellm/alias",
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: SecretOptions {
                    optional_params: Some(&fixture.params),
                    timeout: Some(timeout),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(deleted, fixture.response);
    assert_eq!(
        take_calls(&fixture.calls),
        [Call::Delete {
            name: "litellm/alias".to_owned(),
            window: 7,
            params: Some(fixture.params.0.clone()),
            timeout: Some(timeout),
        }]
    );
}

#[tokio::test]
async fn stored_manager_forwards_rotate() {
    let fixture = recorded_manager();
    let value = SecretString::from("sk-new");
    let timeout = SecretTimeout::Total(Duration::from_secs(4));
    let rotated = fixture
        .manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&fixture.params),
                timeout: Some(timeout),
            },
        })
        .await
        .unwrap();
    assert_eq!(rotated, fixture.response);
    assert_eq!(
        take_calls(&fixture.calls),
        [Call::Rotate {
            current: "litellm/old".to_owned(),
            new: "litellm/new".to_owned(),
            value: "sk-new".to_owned(),
            params: Some(fixture.params.0.clone()),
            timeout: Some(timeout),
        }]
    );
}

#[tokio::test]
async fn stored_manager_rejects_sync_read() {
    let fixture = recorded_manager();
    let error = fixture
        .manager
        .sync_read_secret(
            "litellm/alias",
            SecretOptions {
                optional_params: Some(&fixture.params),
                timeout: None,
            },
        )
        .unwrap_err();
    assert!(matches!(error, StoredKeyError::SyncRead));
    assert!(take_calls(&fixture.calls).is_empty());
}
