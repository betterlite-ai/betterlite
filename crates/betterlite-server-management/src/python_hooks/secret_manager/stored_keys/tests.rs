#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use betterlite_pyhost::call_error::CallError;
use betterlite_pyhost::json_values::ValueError;
use betterlite_secret_managers::custom_interface::{
    CustomOperationFailure, CustomSecretError, CustomSecretOperation,
};
use betterlite_secret_managers::secret_contracts::RotationError;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretTag, SecretTags, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyMap;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter as _;
use betterlite_secret_managers::secret_contracts::stored_keys::error::StoredKeyError;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::{TempDir, tempdir};

use super::super::{PythonSecretManager, load_secret_manager};
use crate::python_hooks::PythonHooks;
use crate::python_hooks::test_support;

const BASE_CLASS: &str = r#"class CustomSecretManager:
    def __init__(self, secret_manager_name=None, **kwargs):
        self.secret_manager_name = (
            "custom_secret_manager" if secret_manager_name is None else secret_manager_name
        )

    async def async_write_secret(
        self,
        secret_name,
        secret_value,
        description=None,
        optional_params=None,
        timeout=None,
        tags=None,
    ):
        raise NotImplementedError(
            f"Write operations are not implemented for {self.secret_manager_name}. "
            "Override async_write_secret() to add write support."
        )

    async def async_delete_secret(
        self,
        secret_name,
        recovery_window_in_days=7,
        optional_params=None,
        timeout=None,
    ):
        raise NotImplementedError(
            f"Delete operations are not implemented for {self.secret_manager_name}. "
            "Override async_delete_secret() to add delete support."
        )

    async def async_rotate_secret(
        self,
        current_secret_name,
        new_secret_name,
        new_secret_value,
        optional_params=None,
        timeout=None,
    ):
        old_secret = await self.async_read_secret(
            secret_name=current_secret_name,
            optional_params=optional_params,
            timeout=timeout,
        )
        if old_secret is None:
            raise ValueError(f"Current secret {current_secret_name} not found")
        created = await self.async_write_secret(
            secret_name=new_secret_name,
            secret_value=new_secret_value,
            description=f"Rotated from {current_secret_name}",
            optional_params=optional_params,
            timeout=timeout,
        )
        new_secret = await self.async_read_secret(
            secret_name=new_secret_name,
            optional_params=optional_params,
            timeout=timeout,
        )
        if new_secret is None:
            raise ValueError(f"Failed to verify new secret {new_secret_name}")
        await self.async_delete_secret(
            secret_name=current_secret_name,
            recovery_window_in_days=7,
            optional_params=optional_params,
            timeout=timeout,
        )
        return created
"#;

const ECHO_WRITE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        if kwargs["secret_name"] == "missing":
            return None
        params = kwargs["optional_params"]
        namespace = params.get("namespace") if isinstance(params, dict) else None
        return f"{kwargs['secret_name']}|{','.join(sorted(kwargs))}|{namespace}"

    async def async_write_secret(self, **kwargs):
        return {"keys": ",".join(sorted(kwargs)), **kwargs}

    async def async_delete_secret(self, **kwargs):
        return {"keys": ",".join(sorted(kwargs)), **kwargs}
"#;

const RAISING_READ: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        raise RuntimeError("read boom")
"#;

const NON_TEXT_READ: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return 7
"#;

const ANSWER_TYPES: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return None

    async def async_write_secret(self, **kwargs):
        answers = {
            "none": None,
            "bool": True,
            "negative": -7,
            "big": 2**63,
            "float": 1.5,
            "text": "not-a-dict",
            "list": [1],
        }
        return answers[kwargs["secret_name"]]
"#;

const NON_JSON_WRITE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return None

    async def async_write_secret(self, **kwargs):
        return {1, 2}
"#;

const MISSING_WRITE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return None
"#;

const ROTATE_OVERRIDE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    calls = []

    async def async_read_secret(self, **kwargs):
        Manager.calls.append(["read"])
        return "sk-old"

    async def async_write_secret(self, **kwargs):
        Manager.calls.append(["write"])
        return {}

    async def async_delete_secret(self, **kwargs):
        Manager.calls.append(["delete"])
        return {}

    async def async_rotate_secret(self, **kwargs):
        Manager.calls.append(["rotate"])
        return {
            "keys": ",".join(sorted(kwargs)),
            "methods": ",".join(call[0] for call in Manager.calls),
            **kwargs,
        }
"#;

const ROTATE_BASE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    calls = []

    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        Manager.calls.append({
            "method": "read",
            "secret_name": secret_name,
            "optional_params": optional_params,
            "timeout": timeout,
        })
        if secret_name == "litellm/old-alias":
            return "sk-old"
        if secret_name == "litellm/new-alias":
            return "sk-new"
        return None

    async def async_write_secret(
        self,
        secret_name,
        secret_value,
        description=None,
        optional_params=None,
        timeout=None,
        tags=None,
    ):
        Manager.calls.append({
            "method": "write",
            "secret_name": secret_name,
            "secret_value": secret_value,
            "description": description,
            "optional_params": optional_params,
            "timeout": timeout,
            "tags": tags,
        })
        return {"written": secret_name, "calls": Manager.calls}

    async def async_delete_secret(
        self,
        secret_name,
        recovery_window_in_days=7,
        optional_params=None,
        timeout=None,
    ):
        Manager.calls.append({
            "method": "delete",
            "secret_name": secret_name,
            "recovery_window_in_days": recovery_window_in_days,
            "optional_params": optional_params,
            "timeout": timeout,
        })
        return {"deleted": secret_name}
"#;

const ROTATE_RAISES: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return None

    async def async_rotate_secret(self, **kwargs):
        raise ValueError("rotate boom")
"#;

const ROTATE_NON_DICT: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return None

    async def async_rotate_secret(self, **kwargs):
        return [1]
"#;

const SLEEPING_WRITE: &str = r#"
import asyncio
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, **kwargs):
        return None

    async def async_write_secret(self, **kwargs):
        await asyncio.sleep(5)
        return {}
"#;

const WRITE_MAPPING_ANSWER: &str = r#"{
    "description": "a description",
    "keys": "description,optional_params,secret_name,secret_value,tags",
    "optional_params": {"namespace": "team-a"},
    "secret_name": "litellm/alias-one",
    "secret_value": "sk-new-key",
    "tags": {"team": "core"}
}"#;

const WRITE_NONE_ANSWER: &str = r#"{
    "description": null,
    "keys": "description,optional_params,secret_name,secret_value,tags",
    "optional_params": null,
    "secret_name": "litellm/alias-one",
    "secret_value": "sk-new-key",
    "tags": null
}"#;

const WRITE_LIST_TAGS_ANSWER: &str = r#"{
    "description": null,
    "keys": "description,optional_params,secret_name,secret_value,tags",
    "optional_params": null,
    "secret_name": "litellm/alias-one",
    "secret_value": "sk-new-key",
    "tags": [{"Key": "owner", "Value": "core"}]
}"#;

const DELETE_WITH_PARAMS_ANSWER: &str = r#"{
    "keys": "optional_params,secret_name",
    "optional_params": {"namespace": "team-a"},
    "secret_name": "litellm/alias-one"
}"#;

const DELETE_NONE_PARAMS_ANSWER: &str = r#"{
    "keys": "optional_params,secret_name",
    "optional_params": null,
    "secret_name": "litellm/alias-one"
}"#;

const ROTATE_OVERRIDE_ANSWER: &str = r#"{
    "current_secret_name": "litellm/old-alias",
    "keys": "current_secret_name,new_secret_name,new_secret_value,optional_params",
    "methods": "rotate",
    "new_secret_name": "litellm/new-alias",
    "new_secret_value": "sk-new-key",
    "optional_params": {"namespace": "team-a"}
}"#;

const BASE_ROTATE_ANSWER: &str = r#"{
    "written": "litellm/new-alias",
    "calls": [
        {
            "method": "read",
            "secret_name": "litellm/old-alias",
            "optional_params": {"namespace": "team-a"},
            "timeout": null
        },
        {
            "method": "write",
            "secret_name": "litellm/new-alias",
            "secret_value": "sk-new-key",
            "description": "Rotated from litellm/old-alias",
            "optional_params": {"namespace": "team-a"},
            "timeout": null,
            "tags": null
        },
        {
            "method": "read",
            "secret_name": "litellm/new-alias",
            "optional_params": {"namespace": "team-a"},
            "timeout": null
        },
        {
            "method": "delete",
            "secret_name": "litellm/old-alias",
            "recovery_window_in_days": 7,
            "optional_params": {"namespace": "team-a"},
            "timeout": null
        }
    ]
}"#;

struct Fixture {
    directory: TempDir,
    config_path: PathBuf,
    service: PythonHooks,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.yaml");
        fs::write(&config_path, b"model_list: []\n").unwrap();
        let package = directory.path().join("betterlite").join("integrations");
        fs::create_dir_all(&package).unwrap();
        fs::write(directory.path().join("betterlite/__init__.py"), "").unwrap();
        fs::write(
            directory.path().join("betterlite/integrations/__init__.py"),
            "",
        )
        .unwrap();
        fs::write(package.join("custom_secret_manager.py"), BASE_CLASS).unwrap();
        let service = test_support::service(Some(config_path.clone()));
        Self {
            directory,
            config_path,
            service,
        }
    }

    fn manager(&self, source: &str) -> PythonSecretManager {
        fs::write(self.directory.path().join("custom_manager.py"), source).unwrap();
        load_secret_manager(
            &self.service,
            Some(&self.config_path),
            Some("custom_manager.Manager"),
        )
        .unwrap()
    }
}

fn custom_failure<T>(result: Result<T, StoredKeyError>) -> CustomOperationFailure {
    match result {
        Ok(_) => panic!("expected a custom operation failure"),
        Err(StoredKeyError::Custom(CustomSecretError::Operation(failure))) => failure,
        Err(other) => panic!("expected a custom operation failure, got {other}"),
    }
}

fn rotation_failure<T>(result: Result<T, RotationError<StoredKeyError>>) -> CustomOperationFailure {
    match result {
        Ok(_) => panic!("expected a rotation operation failure"),
        Err(RotationError::Operation {
            source: StoredKeyError::Custom(CustomSecretError::Operation(failure)),
        }) => failure,
        Err(other) => panic!("expected a rotation operation failure, got {other}"),
    }
}

async fn write_failure(manager: &PythonSecretManager, name: &str) -> CustomOperationFailure {
    let value = SecretString::from("sk-value");
    custom_failure(
        manager
            .async_write_secret(SecretWrite {
                secret_name: name,
                secret_value: &value,
                description: None,
                options: SecretOptions::default(),
                tags: None,
            })
            .await,
    )
}

async fn assert_write_type_error(manager: &PythonSecretManager, name: &str, expected_type: &str) {
    let failure = write_failure(manager, name).await;
    assert_eq!(failure.operation, CustomSecretOperation::AsyncWrite);
    assert_eq!(failure.exception_type, "TypeError");
    assert_eq!(
        failure.message,
        format!("async_write_secret returned {expected_type}, expected dict")
    );
}

#[tokio::test]
async fn stored_write_passes_the_five_keywords_and_answers_the_dict() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ECHO_WRITE);
    let params: StoredKeyMap = serde_json::from_str(r#"{"namespace":"team-a"}"#).unwrap();
    let tags = SecretTags::Mapping(BTreeMap::from([("team".to_owned(), "core".to_owned())]));
    let value = SecretString::from("sk-new-key");
    let response = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias-one",
            secret_value: &value,
            description: Some("a description"),
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
            tags: Some(&tags),
        })
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(WRITE_MAPPING_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_write_sends_none_description_params_and_tags() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ECHO_WRITE);
    let value = SecretString::from("sk-new-key");
    let response = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias-one",
            secret_value: &value,
            description: None,
            options: SecretOptions::default(),
            tags: None,
        })
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(WRITE_NONE_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_write_sends_list_tags_as_pascal_case_entries() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ECHO_WRITE);
    let tags = SecretTags::List(vec![SecretTag {
        key: "owner".to_owned(),
        value: "core".to_owned(),
    }]);
    let value = SecretString::from("sk-new-key");
    let response = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias-one",
            secret_value: &value,
            description: None,
            options: SecretOptions::default(),
            tags: Some(&tags),
        })
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(WRITE_LIST_TAGS_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_read_passes_secret_name_and_optional_params() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ECHO_WRITE);
    let params: StoredKeyMap = serde_json::from_str(r#"{"namespace":"team-a"}"#).unwrap();
    let secret = manager
        .async_read_secret(
            "litellm/old-alias",
            SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        secret.expose_secret(),
        "litellm/old-alias|optional_params,secret_name|team-a"
    );
    let without_params = manager
        .async_read_secret("litellm/old-alias", SecretOptions::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        without_params.expose_secret(),
        "litellm/old-alias|optional_params,secret_name|None"
    );
    let missing = manager
        .async_read_secret("missing", SecretOptions::default())
        .await
        .unwrap();
    assert!(missing.is_none());
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_read_exception_is_an_operation_failure() {
    let fixture = Fixture::new();
    let manager = fixture.manager(RAISING_READ);
    let failure = custom_failure(
        manager
            .async_read_secret("litellm/old-alias", SecretOptions::default())
            .await,
    );
    assert_eq!(failure.operation, CustomSecretOperation::AsyncRead);
    assert_eq!(failure.exception_type, "RuntimeError");
    assert_eq!(failure.message, "read boom");
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_read_non_text_answer_is_an_operation_failure() {
    let fixture = Fixture::new();
    let manager = fixture.manager(NON_TEXT_READ);
    let failure = custom_failure(
        manager
            .async_read_secret("litellm/old-alias", SecretOptions::default())
            .await,
    );
    assert_eq!(failure.operation, CustomSecretOperation::AsyncRead);
    assert_eq!(failure.exception_type, "TypeError");
    assert_eq!(
        failure.message,
        "async_read_secret returned int, expected str or None"
    );
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_write_non_dict_answers_name_their_types() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ANSWER_TYPES);
    assert_write_type_error(&manager, "none", "NoneType").await;
    assert_write_type_error(&manager, "bool", "bool").await;
    assert_write_type_error(&manager, "negative", "int").await;
    assert_write_type_error(&manager, "big", "int").await;
    assert_write_type_error(&manager, "float", "float").await;
    assert_write_type_error(&manager, "text", "str").await;
    assert_write_type_error(&manager, "list", "list").await;
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_write_non_json_answer_is_a_host_failure() {
    let fixture = Fixture::new();
    let manager = fixture.manager(NON_JSON_WRITE);
    let value = SecretString::from("sk-value");
    let outcome = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias-one",
            secret_value: &value,
            description: None,
            options: SecretOptions::default(),
            tags: None,
        })
        .await;
    let Err(StoredKeyError::Custom(CustomSecretError::Host { operation, source })) = outcome else {
        panic!("expected a host failure");
    };
    assert_eq!(operation, CustomSecretOperation::AsyncWrite);
    let inner = source
        .get_ref()
        .and_then(|error| error.downcast_ref::<CallError>());
    let Some(CallError::Value(ValueError::Unsupported { type_name })) = inner else {
        panic!("expected the ValueError source");
    };
    assert_eq!(type_name.as_str(), "set");
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_delete_passes_secret_name_and_optional_params_only() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ECHO_WRITE);
    let params: StoredKeyMap = serde_json::from_str(r#"{"namespace":"team-a"}"#).unwrap();
    let response = manager
        .async_delete_secret(
            "litellm/alias-one",
            DeleteOptions {
                recovery_window_in_days: 3,
                operation: SecretOptions {
                    optional_params: Some(&params),
                    timeout: None,
                },
            },
        )
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(DELETE_WITH_PARAMS_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_delete_sends_none_optional_params() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ECHO_WRITE);
    let response = manager
        .async_delete_secret("litellm/alias-one", DeleteOptions::default())
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(DELETE_NONE_PARAMS_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_delete_without_an_override_is_an_operation_failure() {
    let fixture = Fixture::new();
    let manager = fixture.manager(MISSING_WRITE);
    let failure = custom_failure(
        manager
            .async_delete_secret("litellm/alias-one", DeleteOptions::default())
            .await,
    );
    assert_eq!(failure.operation, CustomSecretOperation::AsyncDelete);
    assert_eq!(failure.exception_type, "NotImplementedError");
    assert!(
        failure
            .message
            .contains("Delete operations are not implemented")
    );
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_write_without_an_override_is_an_operation_failure() {
    let fixture = Fixture::new();
    let manager = fixture.manager(MISSING_WRITE);
    let failure = write_failure(&manager, "litellm/alias-one").await;
    assert_eq!(failure.operation, CustomSecretOperation::AsyncWrite);
    assert_eq!(failure.exception_type, "NotImplementedError");
    assert!(
        failure
            .message
            .contains("Write operations are not implemented")
    );
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_rotate_calls_the_override_once_with_four_keywords() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ROTATE_OVERRIDE);
    let params: StoredKeyMap = serde_json::from_str(r#"{"namespace":"team-a"}"#).unwrap();
    let value = SecretString::from("sk-new-key");
    let response = manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old-alias",
            new_secret_name: "litellm/new-alias",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        })
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(ROTATE_OVERRIDE_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_rotate_without_override_runs_base_steps() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ROTATE_BASE);
    let params: StoredKeyMap = serde_json::from_str(r#"{"namespace":"team-a"}"#).unwrap();
    let value = SecretString::from("sk-new-key");
    let response = manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old-alias",
            new_secret_name: "litellm/new-alias",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&params),
                timeout: None,
            },
        })
        .await
        .unwrap();
    let expected: StoredKeyMap = serde_json::from_str(BASE_ROTATE_ANSWER).unwrap();
    assert_eq!(response, expected);
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_rotate_exception_is_a_rotation_operation() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ROTATE_RAISES);
    let value = SecretString::from("sk-new-key");
    let failure = rotation_failure(
        manager
            .async_rotate_secret(SecretRotation {
                current_secret_name: "litellm/old-alias",
                new_secret_name: "litellm/new-alias",
                new_secret_value: &value,
                options: SecretOptions::default(),
            })
            .await,
    );
    assert_eq!(failure.operation, CustomSecretOperation::AsyncRotate);
    assert_eq!(failure.exception_type, "ValueError");
    assert_eq!(failure.message, "rotate boom");
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_rotate_non_dict_answer_is_a_rotation_operation() {
    let fixture = Fixture::new();
    let manager = fixture.manager(ROTATE_NON_DICT);
    let value = SecretString::from("sk-new-key");
    let failure = rotation_failure(
        manager
            .async_rotate_secret(SecretRotation {
                current_secret_name: "litellm/old-alias",
                new_secret_name: "litellm/new-alias",
                new_secret_value: &value,
                options: SecretOptions::default(),
            })
            .await,
    );
    assert_eq!(failure.operation, CustomSecretOperation::AsyncRotate);
    assert_eq!(failure.exception_type, "TypeError");
    assert_eq!(
        failure.message,
        "async_rotate_secret returned list, expected dict"
    );
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn stored_write_past_deadline_is_a_host_failure() {
    let fixture = Fixture::new();
    let mut manager = fixture.manager(SLEEPING_WRITE);
    manager.deadline = Duration::from_millis(100);
    let value = SecretString::from("sk-new-key");
    let outcome = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias-one",
            secret_value: &value,
            description: None,
            options: SecretOptions::default(),
            tags: None,
        })
        .await;
    let Err(StoredKeyError::Custom(CustomSecretError::Host { operation, source })) = outcome else {
        panic!("expected a host failure");
    };
    assert_eq!(operation, CustomSecretOperation::AsyncWrite);
    assert!(!source.to_string().is_empty());
    fixture.service.shutdown().await;
}
