#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::mock::ProviderRequest;
use betterlite_postgres_fixture::connection::RandomDatabaseName;
use serde::de::DeserializeOwned;
use tempfile::TempDir;

use crate::case::{Case, decode_case};
use crate::cli::Options;
use crate::http::Response;
use crate::insights_http::pair::GATEWAY_BINARY;
use crate::runner::{DatabaseEnvironment, run_group_with_url};

// a case under tools/oracle/cases goes through the production decoder and is named after its file
pub(crate) fn case_file(folder: &str, name: &str) -> Case {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("cases")
        .join(folder)
        .join(format!("{name}.yaml"));
    let case = decode_case(&path, &fs::read(&path).unwrap()).unwrap();
    assert_eq!(case.name, name);
    case
}

// the named cases share one boot of each gateway, so they must share one config
pub(crate) fn boot_pair(folder: &str, names: &[&str]) -> Option<TempDir> {
    // edited test shards run this package without building the gateway binary; booted-tests builds it
    if !Path::new(GATEWAY_BINARY).exists() {
        return None;
    }
    let root = tempfile::tempdir().unwrap();
    let cases: Vec<_> = names.iter().map(|name| case_file(folder, name)).collect();
    let options = Options {
        self_check: false,
        paths: Vec::new(),
    };
    let environment =
        <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")]).unwrap();
    let outcomes = run_group_with_url(
        &options,
        root.path(),
        &cases,
        environment.postgres_test_url.as_ref(),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_eq!(outcomes, vec![false; names.len()]);
    Some(root)
}

// a steps case keeps its last response here and every provider request of the walk
pub(crate) fn capture(root: &Path, name: &str, side: &str) -> Response {
    read_artifact(&artifact_directory(root, name).join(format!("client-{side}.json")))
}

pub(crate) fn provider_requests(root: &Path, name: &str, side: &str) -> Vec<ProviderRequest> {
    read_artifact(&artifact_directory(root, name).join(format!("provider-{side}.json")))
}

fn artifact_directory(root: &Path, name: &str) -> PathBuf {
    let mut entries = fs::read_dir(root.join(name)).unwrap();
    let directory = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    directory
}

fn read_artifact<T>(path: &Path) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
