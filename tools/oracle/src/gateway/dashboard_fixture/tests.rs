#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::helpers::sync_litellm;
use rstest::rstest;
use tempfile::TempDir;

use super::{FLAT, READY, VARIABLE};
use crate::OracleError;
use crate::case::decode_case;
use crate::cli::Options;
use crate::gateway::{GatewayInput, spec};
use crate::process::{Gateway, GatewaySpec};

fn ui_path(specification: &GatewaySpec) -> PathBuf {
    specification
        .env
        .iter()
        .find_map(|(name, value)| (name == VARIABLE).then(|| PathBuf::from(value)))
        .unwrap()
}

#[rstest]
#[case::ready(READY, "login/index.html")]
#[case::flat(FLAT, "connect.html")]
fn independent_copies(#[case] source: &str, #[case] page: &str) {
    sync_litellm(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).unwrap();
    let directory = TempDir::new().unwrap();
    let input = GatewayInput {
        options: &Options {
            self_check: false,
            paths: Vec::new(),
        },
        group_dir: directory.path(),
        config_path: Path::new("config.yaml"),
        case_env: &BTreeMap::from([(VARIABLE.to_owned(), source.to_owned())]),
    };
    let mut first = spec(&input, true, 1).unwrap();
    let second = spec(&input, false, 2).unwrap();
    let left = ui_path(&first);
    let right = ui_path(&second);
    assert!(left.is_absolute());
    assert!(right.is_absolute());
    assert!(left.starts_with(directory.path().canonicalize().unwrap()));
    assert_ne!(left, right);
    let original = fs::read(left.join(page)).unwrap();
    fs::write(left.join(page), "changed").unwrap();
    assert_eq!(fs::read(right.join(page)).unwrap(), original);
    assert!(right.join("_next/app.js").is_file());
    first.command = PathBuf::from("/bin/true");
    first.cwd = directory.path().to_owned();
    first.args.clear();
    let mut gateway = Gateway::start(first).unwrap();
    assert!(gateway.child.wait().unwrap().success());
    drop(gateway);
    drop(input);
    assert!(!left.exists());
    assert!(!right.exists());
}

#[rstest]
#[case::relative("ready")]
#[case::other("tools/oracle/fixtures/dashboard-static/ready/")]
#[case::empty("")]
fn passes_other_paths(#[case] path: &str) {
    let directory = TempDir::new().unwrap();
    let input = GatewayInput {
        options: &Options {
            self_check: true,
            paths: Vec::new(),
        },
        group_dir: directory.path(),
        config_path: Path::new("config.yaml"),
        case_env: &BTreeMap::from([(VARIABLE.to_owned(), path.to_owned())]),
    };
    let command = spec(&input, false, 2).unwrap();
    assert_eq!(ui_path(&command), Path::new(path));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[rstest]
fn replays_the_http_case_corpus(
    #[files("fuzz/corpus/http_case/dashboard-static-valid/*.yaml")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let case = decode_case(&path, &bytes).unwrap();
    assert!(!case.steps.unwrap().is_empty());
    assert_eq!(
        bytes,
        fs::read(Path::new("cases/ui/static").join(path.file_name().unwrap())).unwrap()
    );
}

#[test]
fn collision_keeps_unrelated_files() {
    let directory = TempDir::new().unwrap();
    let occupied = directory.path().join("litellm.log.ui");
    fs::create_dir_all(&occupied).unwrap();
    let existing = occupied.join("existing");
    fs::write(&existing, "original").unwrap();
    let input = GatewayInput {
        options: &Options {
            self_check: false,
            paths: Vec::new(),
        },
        group_dir: directory.path(),
        config_path: Path::new("config.yaml"),
        case_env: &BTreeMap::from([(VARIABLE.to_owned(), READY.to_owned())]),
    };
    assert!(matches!(
        spec(&input, true, 1),
        Err(OracleError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::AlreadyExists
    ));
    drop(input);
    assert_eq!(fs::read_to_string(existing).unwrap(), "original");
}
