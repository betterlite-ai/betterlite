#![cfg(test)]

use std::fs;
use std::iter::Peekable;
use std::path::Path;

use betterlite_oracle_runner::mock::MAX_BODY;
use betterlite_postgres_fixture::connection::RandomDatabaseName;
use betterlite_postgres_fixture::discovery_skills::DiscoverySeed;
use rstest::rstest;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

use crate::OracleError;
use crate::case::{Case, decode_case};
use crate::cli::Options;
use crate::http::Response;
use crate::runner::{DatabaseEnvironment, run_group_with_url};

mod discovery_capture_contract;

fn http_case(name: &str) -> Case {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("cases/http/discovery-parity")
        .join(format!("{name}.yaml"));
    let case = decode_case(&path, &fs::read(&path).unwrap()).unwrap();
    assert_eq!(case.name, name);
    case
}

#[rstest]
#[case::absent("absent", Ok(None))]
#[case::empty("empty", Ok(Some(DiscoverySeed::Empty)))]
#[case::catalog("catalog", Ok(Some(DiscoverySeed::Catalog)))]
#[case::limit("limit", Ok(Some(DiscoverySeed::Limit)))]
#[case::unknown("unknown-variant", Err(()))]
#[case::map("wrong-type", Err(()))]
#[case::sequence("sequence", Err(()))]
#[case::truncated("truncated", Err(()))]
fn discovery_case_decode(#[case] file: &str, #[case] expected: Result<Option<DiscoverySeed>, ()>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/corpus/discovery_case")
        .join(format!("{file}.yaml"));
    let decoded = decode_case(&path, &fs::read(&path).unwrap());
    match expected {
        Ok(seed) => assert_eq!(
            decoded.unwrap().database.unwrap().seed.discovery_skills,
            seed
        ),
        Err(()) => assert!(matches!(decoded, Err(OracleError::CaseParse { .. }))),
    }
}

#[test]
fn replays_the_discovery_case_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/discovery_case");
    let mut entries = fs::read_dir(root).unwrap().peekable();
    assert!(entries.peek().is_some());
    replay(entries);
}

fn replay(entries: Peekable<fs::ReadDir>) {
    for entry in entries {
        let path = entry.unwrap().path();
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() <= MAX_BODY);
        let _result = decode_case(&path, &bytes);
    }
}

fn run_proxies(names: &[&str]) -> Option<TempDir> {
    // edited test shards run this package without building the gateway binary; booted-tests builds it
    if !Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug/betterlite")
        .exists()
    {
        return None;
    }
    let root = tempfile::tempdir().unwrap();
    let cases: Vec<_> = names.iter().map(|name| http_case(name)).collect();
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

fn capture(root: &Path, name: &str, side: &str) -> Response {
    let mut entries = fs::read_dir(root.join(name)).unwrap();
    let directory = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    let path = directory.join(format!("client-{side}.json"));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn skills(response: &Response) -> &[Value] {
    assert_eq!(response.status, 200);
    assert_eq!(response.headers["content-type"], "application/json");
    assert_eq!(
        response.body["$schema"],
        "https://schemas.agentskills.io/discovery/0.2.0/schema.json"
    );
    response.body["skills"].as_array().unwrap()
}

fn assert_catalog(skills: &[Value]) {
    let name = "a".repeat(64);
    let description = "\u{e9}".repeat(1_024);
    let expected = [
        ("first", "field-notes", "Manifest text"),
        ("title", "title-only", "Title Only"),
        ("second", "field-notes-2", "Stored text"),
        ("id-only", "id-only", "id-only"),
        ("third", "field-notes-3", "field-notes-3"),
        ("!!!", "skill", "..."),
        ("long", name.as_str(), description.as_str()),
    ];
    assert_eq!(skills.len(), expected.len());
    for (skill, (id, title, summary)) in skills.iter().zip(expected) {
        assert_eq!(skill["name"], title);
        assert_eq!(skill["description"], summary);
        assert_eq!(skill["type"], "archive");
        assert_eq!(
            skill["url"],
            format!("https://skills.example.test/v1/skills/{id}/archive")
        );
        let hash = skill["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        assert_eq!(hex::decode(hash).unwrap().len(), 32);
    }
}

fn assert_download(download: Response, digest: &Value) {
    assert_eq!(download.status, 200);
    assert_eq!(download.headers["content-type"], "application/zip");
    assert_eq!(
        download.headers["content-disposition"],
        r#"attachment; filename="first.zip""#
    );
    let bytes: Vec<u8> = serde_json::from_value(download.body).unwrap();
    assert!(bytes.starts_with(b"PK\x03\x04"));
    let actual = hex::encode(Sha256::digest(&bytes));
    assert_eq!(*digest, format!("sha256:{actual}"));
}

fn assert_catalog_side(root: &Path, side: &str) {
    let index = capture(root, "index-catalog", side);
    let entries = skills(&index);
    assert_catalog(entries);
    let alias = capture(root, "legacy-index-catalog", side);
    assert_eq!(skills(&alias), entries);
    let download = capture(root, "archive-download", side);
    let repeat = capture(root, "archive-repeat", side);
    assert_eq!(download.body, repeat.body);
    let digest = &entries[0]["digest"];
    assert_download(download, digest);
    assert_download(repeat, digest);
    for name in ["archive-missing", "archive-invalid", "archive-no-content"] {
        let response = capture(root, name, side);
        assert_eq!(response.status, 404);
        assert_eq!(response.headers["content-type"], "application/json");
        let body = response.body.as_object().unwrap();
        assert_eq!(body.len(), 1);
        assert!(body["detail"].is_string());
    }
}

#[test]
fn discovery_catalog_http() {
    let Some(root) = run_proxies(&[
        "index-catalog",
        "legacy-index-catalog",
        "archive-download",
        "archive-repeat",
        "archive-missing",
        "archive-invalid",
        "archive-no-content",
    ]) else {
        return;
    };
    assert_catalog_side(root.path(), "litellm");
    assert_catalog_side(root.path(), "betterlite");
}

fn assert_limit(response: &Response) {
    let entries = skills(response);
    assert_eq!(entries.len(), 1_000);
    for (entry, number) in entries.iter().zip(1_u32..=1_000) {
        let id = format!("discovery-limit-{number:04}");
        assert_eq!(entry["name"], id);
        assert_eq!(entry["description"], id);
        assert_eq!(
            entry["url"],
            format!("https://skills.example.test/v1/skills/{id}/archive")
        );
    }
}

#[test]
fn discovery_limit_http() {
    let Some(root) = run_proxies(&["index-limit"]) else {
        return;
    };
    assert_limit(&capture(root.path(), "index-limit", "litellm"));
    assert_limit(&capture(root.path(), "index-limit", "betterlite"));
}
