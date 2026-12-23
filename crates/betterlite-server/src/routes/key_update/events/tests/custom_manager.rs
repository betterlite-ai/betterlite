#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_server_management::key_info::access_support::empty_team_lookup;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::secret_manager::{
    PythonSecretManager, load_secret_manager,
};
use tempfile::{TempDir, tempdir};

use super::{deliver_generated, lookup_with, stored_dispatcher, stored_settings};

const BASE_CLASS: &str = r#"class CustomSecretManager:
    def __init__(self, secret_manager_name=None, **kwargs):
        self.secret_manager_name = (
            "custom_secret_manager" if secret_manager_name is None else secret_manager_name
        )
"#;

const MANAGER: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

RECORD = __RECORD__

class Manager(CustomSecretManager):
    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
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
        with open(RECORD, "w", encoding="utf-8") as record:
            record.write(f"{secret_name}\n{secret_value}")
        return {"secret_name": secret_name}
"#;

struct Fixture {
    directory: TempDir,
    config_path: PathBuf,
    hooks: PythonHooks,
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
        let hooks = PythonHooks::new(Some(config_path.clone()));
        Self {
            directory,
            config_path,
            hooks,
        }
    }

    fn record_path(&self) -> PathBuf {
        self.directory.path().join("record.txt")
    }

    fn load(&self, source: &str) -> PythonSecretManager {
        fs::write(self.directory.path().join("custom_manager.py"), source).unwrap();
        load_secret_manager(
            &self.hooks,
            Some(&self.config_path),
            Some("custom_manager.Manager"),
        )
        .unwrap()
    }
}

#[tokio::test]
async fn stored_custom_manager_writes_the_generated_key() {
    let fixture = Fixture::new();
    let record = fixture.record_path();
    let record_text = record.to_str().unwrap();
    let source = MANAGER.replace("__RECORD__", &format!("{record_text:?}"));
    let manager = fixture.load(&source);
    let writer: Arc<dyn StoredKeyWriter> = Arc::new(manager);
    let dispatch = stored_dispatcher(
        stored_settings(true),
        lookup_with(writer),
        empty_team_lookup(),
    );
    deliver_generated(
        &dispatch,
        r#"{"key_alias":"alias-a"}"#,
        r#"{"key":"sk-new-key","token_id":"tok-1","key_alias":"alias-a"}"#,
    )
    .await;
    assert_eq!(
        fs::read_to_string(&record).unwrap(),
        "litellm/alias-a\nsk-new-key"
    );
    fixture.hooks.shutdown().await;
}
