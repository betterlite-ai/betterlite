#![cfg(test)]

use betterlite_models::decisions::Json;
use rstest::rstest;

use super::harness::request_fixture;
use super::{CHAT, facts_with, json, run_core, slot_of};

#[rstest]
#[case::absent(&[], None, 0, false)]
#[case::version(
    &[("anthropic-version", "2023-06-01")],
    Some(r#"{"custom_llm_provider":"anthropic,bedrock,bedrock_mantle,vertex_ai","extra_headers":{"anthropic-version":"2023-06-01"}}"#),
    1, false
)]
#[case::oauth(
    &[("x-litellm-api-key", "proxy-key"), ("authorization", "Bearer sk-ant-oat-test")],
    Some(r#"{"custom_llm_provider":"anthropic","extra_headers":{"authorization":"Bearer sk-ant-oat-test"}}"#),
    1, true
)]
#[case::both(
    &[("x-litellm-api-key", "proxy-key"), ("authorization", "Bearer sk-ant-oat-test"), ("anthropic-beta", "beta-test")],
    Some(r#"[{"custom_llm_provider":"anthropic,bedrock,bedrock_mantle,vertex_ai","extra_headers":{"anthropic-beta":"beta-test"}},{"custom_llm_provider":"anthropic","extra_headers":{"authorization":"Bearer sk-ant-oat-test"}}]"#),
    2, true
)]
fn provider_header_shapes(
    #[case] headers: &[(&str, &str)],
    #[case] expected: Option<&str>,
    #[case] count: usize,
    #[case] oauth: bool,
) {
    let fixture = request_fixture("http://127.0.0.1:9/v1", "");
    let result = run_core(&fixture, json(CHAT), facts_with(headers, None, None), "{}");
    assert_eq!(
        result.data.get("provider_specific_header"),
        expected.map(json).as_ref()
    );
    assert_eq!(result.provider.scoped.len(), count);
    assert_eq!(result.provider.used_client_oauth_token, oauth);
    assert_eq!(
        slot_of(&result).get("used_client_oauth_token"),
        Some(&Json::Bool(oauth))
    );
}
