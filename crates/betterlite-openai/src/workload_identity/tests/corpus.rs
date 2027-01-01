use std::fs;
use std::path::{Path, PathBuf};

use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use rstest::rstest;

use crate::workload_identity::error::WorkloadIdentityError;
use crate::workload_identity::exchange::{decode_token_exchange, token_from_response};

fn replays(path: &Path, status: u16) -> bool {
    let bytes = fs::read(path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    let decoded = decode_token_exchange(&bytes);
    let response = UpstreamResponse {
        status,
        headers: HeaderMap::new(),
        body: bytes,
    };
    let Err(WorkloadIdentityError::OAuth {
        status: actual,
        error,
        ..
    }) = token_from_response(&response)
    else {
        panic!("expected OAuth error for {name}");
    };
    assert_eq!(actual, status);
    if name == "oauth-denied.json" {
        assert_eq!(error.name.as_deref(), Some("invalid_client"));
        assert_eq!(error.error_type.as_deref(), Some("oauth"));
        assert_eq!(error.param.as_deref(), Some("subject"));
        assert_eq!(error.code.as_deref(), Some("expired"));
    }
    match name.split('-').next().unwrap() {
        "oauth" => decoded.is_err(),
        "valid" | "boundary" => decoded.is_ok(),
        "invalid" => matches!(decoded, Err(WorkloadIdentityError::InvalidField { .. })),
        "malformed" | "truncated" => matches!(decoded, Err(WorkloadIdentityError::EmptyBody)),
        other => panic!("unknown corpus category {other}"),
    }
}

#[rstest]
#[case::grant(400)]
#[case::client(401)]
#[case::scope(403)]
fn replays_the_openai_workload_identity_corpus(#[case] status: u16) {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/openai_workload_identity");
    let seeds: Vec<PathBuf> = fs::read_dir(corpus)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(!seeds.is_empty());
    assert_eq!(seeds.iter().find(|path| !replays(path, status)), None);
}
