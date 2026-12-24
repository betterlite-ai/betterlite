#![cfg(test)]

use betterlite_openai::request::HeaderEntries;
use rstest::rstest;
use secrecy::SecretString;

use super::{HostedPlatform, wire_headers};

#[rstest]
#[case::absent(None, &["application/json"])]
#[case::canonical(Some("Content-Type"), &["application/custom"])]
#[case::lowercase(Some("content-type"), &["application/json", "application/custom"])]
fn chat_content_type(#[case] supplied: Option<&str>, #[case] expected: &[&str]) {
    let mut entries = HeaderEntries::new();
    if let Some(key) = supplied {
        entries.insert(key.to_owned(), String::from("application/custom"));
    }
    let headers = wire_headers(
        HostedPlatform::Perplexity,
        &entries,
        &SecretString::from("key"),
        false,
    )
    .unwrap();
    let content_types: Vec<&str> = headers
        .get_all("content-type")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(content_types, expected);
    assert_eq!(headers.keys_len(), 3);
    assert_eq!(headers.get("accept").unwrap(), "application/json");
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer key");
}
