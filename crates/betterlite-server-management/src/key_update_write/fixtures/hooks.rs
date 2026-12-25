use crate::key_policy_fields::hooks::KeyHooks;
use crate::python_hooks::PythonHooks;
use crate::python_hooks::slots::HookSlot;
use std::fs;
use tempfile::TempDir;

const SCRIPT: &str = r#"
async def accept(data):
    return {}
async def deny(data):
    return {"decision": False}
def synchronous(data):
    return {}
async def policy(data):
    return {"decision": False, "message": "{}|{}|{}|{}".format(data["operation"], data["existing_key"]["key_alias"], data["effective_key"]["key_alias"], data["request"]["key_alias"])}
"#;

pub(crate) struct PythonFixture {
    pub(crate) directory: TempDir,
    pub(crate) service: PythonHooks,
}

impl PythonFixture {
    pub(crate) async fn load(name: &str, policy: bool) -> (Self, KeyHooks) {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.yaml");
        fs::write(&config, b"model_list: []\n").unwrap();
        fs::write(directory.path().join("b1220_hooks.py"), SCRIPT).unwrap();
        let service = PythonHooks::new(Some(config));
        let slot = if policy {
            HookSlot::CustomKeyPolicy
        } else {
            HookSlot::CustomKeyUpdate
        };
        let loaded = service
            .load_hook(slot, &format!("b1220_hooks.{name}"))
            .await
            .unwrap();
        let mut hooks = KeyHooks::default();
        if policy {
            hooks.policy = Some(loaded);
        } else {
            hooks.update = Some(loaded);
        }
        (Self { directory, service }, hooks)
    }
    pub(crate) async fn close(self) {
        self.service.shutdown().await;
        self.directory.close().unwrap();
    }
}
