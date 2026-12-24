#![cfg(test)]

use std::fs::write;
use std::future::ready;
use std::path::{Path, PathBuf};

use secrecy::SecretString;
use tempfile::tempdir;
use thiserror::Error;

use super::{CustomLoaderError, CustomSecretManagerRuntime, load_custom_secret_manager};
use crate::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};

enum ClassKind {
    Custom,
    Other,
}

enum Constructor {
    Works,
    Fails,
}

#[derive(Debug, Error)]
enum RuntimeError {
    #[error("constructor failed")]
    Constructor,
}

struct Runtime {
    class: ClassKind,
    constructor: Constructor,
    name: String,
}

impl CustomSecretManagerRuntime for Runtime {
    type Error = RuntimeError;
    type Manager = Manager;

    fn is_custom_subclass(&mut self, _: &Path, _: &str) -> Result<bool, Self::Error> {
        Ok(matches!(self.class, ClassKind::Custom))
    }

    fn instantiate_without_arguments(&mut self, _: &Path, _: &str) -> Result<Manager, Self::Error> {
        match self.constructor {
            Constructor::Works => Ok(Manager {
                name: self.name.clone(),
            }),
            Constructor::Fails => Err(RuntimeError::Constructor),
        }
    }
}

struct Manager {
    name: String,
}

impl CustomSecretManager for Manager {
    fn secret_manager_name(&self) -> &str {
        &self.name
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        _: &'borrowed str,
        _: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        Box::pin(ready(Ok(None)))
    }

    fn sync_read_secret(
        &self,
        _: &str,
        _: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        Ok(None)
    }
}

#[test]
fn custom_loader_behaviors() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    let config_path = write_config(root, "config.yaml", "general_settings: {}\n");
    write(root.join("custom.py"), "class Manager: pass\n").unwrap();
    assert_successful_install(&config_path);
    assert_required_values(root);
    assert_class_loading_errors(root, &config_path);
}

fn assert_successful_install(config_path: &Path) {
    let mut runtime = runtime(ClassKind::Custom, Constructor::Works);
    let manager =
        load_custom_secret_manager(Some(config_path), Some("custom.Manager"), &mut runtime)
            .unwrap();
    assert_eq!(manager.secret_manager_name(), "custom_secret_manager");
}

fn assert_required_values(root: &Path) {
    let mut runtime = runtime(ClassKind::Custom, Constructor::Works);
    assert!(matches!(
        load_custom_secret_manager(None, Some("custom.Manager"), &mut runtime),
        Err(CustomLoaderError::MissingConfigPath)
    ));
    assert!(matches!(
        load_custom_secret_manager(Some(root), None, &mut runtime),
        Err(CustomLoaderError::MissingManager)
    ));
}

fn assert_class_loading_errors(root: &Path, config_path: &Path) {
    let invalid_path = write_config(root, "invalid-path.yaml", "unused: true\n");
    let mut runtime = runtime(ClassKind::Custom, Constructor::Works);
    assert!(matches!(
        load_custom_secret_manager(
            Some(&invalid_path),
            Some("custom.Manager.Inner"),
            &mut runtime
        ),
        Err(CustomLoaderError::InvalidClassPath)
    ));
    let missing_file = write_config(root, "missing-file.yaml", "unused: true\n");
    assert!(matches!(
        load_custom_secret_manager(Some(&missing_file), Some("absent.Manager"), &mut runtime),
        Err(CustomLoaderError::FileNotFound(_))
    ));
    assert_wrong_base(config_path);
    assert_constructor_error(config_path);
}

fn assert_wrong_base(config_path: &Path) {
    let mut runtime = runtime(ClassKind::Other, Constructor::Works);
    assert!(matches!(
        load_custom_secret_manager(Some(config_path), Some("custom.Manager"), &mut runtime),
        Err(CustomLoaderError::WrongBase(name)) if name == "Manager"
    ));
}

fn assert_constructor_error(config_path: &Path) {
    let mut runtime = runtime(ClassKind::Custom, Constructor::Fails);
    let result =
        load_custom_secret_manager(Some(config_path), Some("custom.Manager"), &mut runtime);
    assert!(matches!(
        result,
        Err(CustomLoaderError::Runtime(RuntimeError::Constructor))
    ));
}

#[test]
fn custom_loader_answers_the_instance() {
    let root = tempdir().unwrap();
    let config_path = write_config(root.path(), "config.yaml", "general_settings: {}\n");
    write(root.path().join("custom.py"), "class Manager: pass\n").unwrap();
    let mut runtime = runtime(ClassKind::Custom, Constructor::Works);
    runtime.name = "oracle_manager".to_owned();
    let manager =
        load_custom_secret_manager(Some(&config_path), Some("custom.Manager"), &mut runtime)
            .unwrap();
    assert_eq!(manager.secret_manager_name(), "oracle_manager");
}

fn runtime(class: ClassKind, constructor: Constructor) -> Runtime {
    Runtime {
        class,
        constructor,
        name: "custom_secret_manager".to_owned(),
    }
}

fn write_config(root: &Path, name: &str, body: &str) -> PathBuf {
    let path = root.join(name);
    write(&path, body).unwrap();
    path
}
