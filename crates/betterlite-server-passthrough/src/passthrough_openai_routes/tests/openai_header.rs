use indexmap::IndexMap;

use super::support::source;
use crate::passthrough_openai_routes::assemble_openai_headers;

fn map(entries: &[(&str, &str)]) -> IndexMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn header<'headers>(
    headers: &'headers IndexMap<String, String>,
    name: &str,
) -> Option<&'headers str> {
    headers.get(name).map(String::as_str)
}

#[test]
fn openai_header_key_sets_both_names() {
    let headers = assemble_openai_headers(Some("sk-test"), &source("/v1/models"), None);
    assert_eq!(header(&headers, "authorization"), Some("Bearer sk-test"));
    assert_eq!(header(&headers, "api-key"), Some("sk-test"));
    assert_eq!(headers.len(), 2);
}

#[test]
fn openai_header_extra_overrides_the_key() {
    let extra = map(&[("api-key", "extra"), ("x-custom", "value")]);
    let headers = assemble_openai_headers(Some("sk-test"), &source("/v1/models"), Some(&extra));
    assert_eq!(header(&headers, "api-key"), Some("extra"));
    assert_eq!(header(&headers, "authorization"), Some("Bearer sk-test"));
    assert_eq!(header(&headers, "x-custom"), Some("value"));
}

#[test]
fn openai_header_adds_beta_for_threads() {
    let headers = assemble_openai_headers(None, &source("/v1/threads/r1"), None);
    assert_eq!(header(&headers, "OpenAI-Beta"), Some("assistants=v2"));
    assert_eq!(headers.len(), 1);
}

#[test]
fn openai_header_adds_beta_for_assistants() {
    let headers = assemble_openai_headers(Some("sk-test"), &source("/v1/assistants"), None);
    assert_eq!(header(&headers, "OpenAI-Beta"), Some("assistants=v2"));
}

#[test]
fn openai_header_beta_key_is_case_sensitive() {
    let extra = map(&[("openai-beta", "custom")]);
    let headers = assemble_openai_headers(Some("sk-test"), &source("/v1/threads/r1"), Some(&extra));
    assert_eq!(header(&headers, "openai-beta"), Some("custom"));
    assert_eq!(header(&headers, "OpenAI-Beta"), Some("assistants=v2"));
}

#[test]
fn openai_header_keeps_an_exact_beta_header() {
    let extra = map(&[("OpenAI-Beta", "custom")]);
    let headers = assemble_openai_headers(Some("sk-test"), &source("/v1/threads/r1"), Some(&extra));
    assert_eq!(header(&headers, "OpenAI-Beta"), Some("custom"));
    assert_eq!(headers.len(), 3);
}

#[test]
fn openai_header_without_key_or_extras_is_empty() {
    let headers = assemble_openai_headers(None, &source("/v1/models"), None);
    assert!(headers.is_empty());
}
