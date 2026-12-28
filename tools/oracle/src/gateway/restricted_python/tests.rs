#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::helpers::sync_litellm;
use rstest::rstest;
use tempfile::TempDir;

use super::{add_to_python_path, restricted_python_dir};
use crate::OracleError;
use crate::cli::Options;
use crate::gateway::{GatewayInput, spec};

fn venv_package(root: &Path) -> PathBuf {
    let package =
        root.join("tools/oracle/litellm/.venv/lib/python3.13/site-packages/RestrictedPython");
    fs::create_dir_all(&package).unwrap();
    package
}

fn entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn python_path(env: &[(String, String)]) -> Option<&str> {
    env.iter()
        .find(|(name, _)| name == "PYTHONPATH")
        .map(|(_, value)| value.as_str())
}

#[test]
fn restricted_python_directory_holds_only_the_link() {
    let root = TempDir::new().unwrap();
    let package = venv_package(root.path());
    fs::create_dir_all(package.join("../litellm")).unwrap();
    let directory = restricted_python_dir(root.path()).unwrap();
    assert_eq!(
        directory,
        root.path().join("target/oracle-restricted-python")
    );
    assert_eq!(entries(&directory), ["RestrictedPython"]);
    assert_eq!(
        fs::read_link(directory.join("RestrictedPython")).unwrap(),
        package
    );
    assert_eq!(restricted_python_dir(root.path()).unwrap(), directory);
    assert_eq!(entries(&directory), ["RestrictedPython"]);
}

#[test]
fn restricted_python_second_call_replaces_a_stale_link() {
    let root = TempDir::new().unwrap();
    let package = venv_package(root.path());
    let directory = root.path().join("target/oracle-restricted-python");
    fs::create_dir_all(&directory).unwrap();
    symlink(
        root.path().join("elsewhere"),
        directory.join("RestrictedPython"),
    )
    .unwrap();
    assert_eq!(restricted_python_dir(root.path()).unwrap(), directory);
    assert_eq!(
        fs::read_link(directory.join("RestrictedPython")).unwrap(),
        package
    );
    assert_eq!(entries(&directory), ["RestrictedPython"]);
}

#[rstest]
#[case::no_venv(false)]
#[case::no_package(true)]
fn restricted_python_missing_venv_folder_names_the_path(#[case] python_folder: bool) {
    let root = TempDir::new().unwrap();
    let library = root.path().join("tools/oracle/litellm/.venv/lib");
    if python_folder {
        fs::create_dir_all(library.join("python3.13/site-packages")).unwrap();
    }
    let error = restricted_python_dir(root.path()).unwrap_err();
    let OracleError::Filesystem { path, .. } = &error else {
        panic!("expected a filesystem error, got {error}");
    };
    assert_eq!(path, &library);
    assert!(!root.path().join("target").exists());
}

#[rstest]
#[case::after_the_case_path(Some("/case/modules"), "/case/modules:/links")]
#[case::alone_without_one(None, "/links")]
#[case::alone_when_empty(Some(""), "/links")]
fn restricted_python_path_keeps_the_case_entry_first(
    #[case] case_path: Option<&str>,
    #[case] expected: &str,
) {
    let mut env = vec![("LITELLM_MASTER_KEY".to_owned(), "oracle-master".to_owned())];
    if let Some(value) = case_path {
        env.push(("PYTHONPATH".to_owned(), value.to_owned()));
    }
    add_to_python_path(&mut env, Path::new("/links")).unwrap();
    assert_eq!(python_path(&env), Some(expected));
    assert_eq!(
        env.iter().filter(|(name, _)| name == "PYTHONPATH").count(),
        1
    );
}

#[rstest]
#[case::litellm_first(false, true, None)]
#[case::self_check(true, false, None)]
#[case::betterlite(false, false, Some("target/oracle-restricted-python"))]
fn restricted_python_spec_adds_the_link_only_for_betterlite(
    #[case] self_check: bool,
    #[case] first: bool,
    #[case] added: Option<&str>,
) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if added.is_some() {
        sync_litellm(&root).unwrap();
    }
    let directory = TempDir::new().unwrap();
    let case_env = BTreeMap::from([("PYTHONPATH".to_owned(), "/case/modules".to_owned())]);
    let input = GatewayInput {
        options: &Options {
            self_check,
            paths: Vec::new(),
        },
        group_dir: directory.path(),
        config_path: Path::new("config.yaml"),
        case_env: &case_env,
    };
    let specification = spec(&input, first, 1).unwrap();
    let value = python_path(&specification.env).unwrap();
    let mut parts = value.split(':');
    assert_eq!(parts.next(), Some("/case/modules"));
    let second = parts.next();
    assert_eq!(second.is_some(), added.is_some());
    if let (Some(entry), Some(suffix)) = (second, added) {
        assert!(entry.ends_with(suffix), "{entry}");
        assert!(!entry.contains("site-packages"));
    }
    assert_eq!(parts.next(), None);
}
