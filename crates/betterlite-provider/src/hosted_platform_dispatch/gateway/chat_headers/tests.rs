#![cfg(test)]

use betterlite_openai::request::HeaderEntries;
use rstest::rstest;
use secrecy::SecretString;

use super::{HostedPlatform, wire_headers};

#[rstest]
#[case::absent(None, "Content-Type", "application/json")]
#[case::canonical(Some("Content-Type"), "Content-Type", "application/custom")]
#[case::lowercase(Some("content-type"), "content-type", "application/custom")]
fn chat_content_type(#[case] supplied: Option<&str>, #[case] name: &str, #[case] expected: &str) {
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
    assert_eq!(headers.len(), 2);
    assert_eq!(headers.get(name).unwrap(), expected);
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer key");
}
