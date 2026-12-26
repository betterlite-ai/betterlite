#![cfg(test)]

use rstest::rstest;

use super::{chat, deployment};

const CHAT: &str = r#"{"messages":[{"role":"user","content":"hi"}]}"#;

// the router attempt found no key, so the standard rerun leaves the startup copy of the provider variable unread
#[rstest]
#[case::moonshot("moonshot", "MOONSHOT_API_KEY")]
#[case::zai("zai", "ZAI_API_KEY")]
fn no_environment_a_keyless_chat_carries_no_environment_key(
    #[case] slug: &str,
    #[case] variable: &str,
) {
    let selected = deployment(
        "",
        &[(variable, "env-secret")],
        r#"{"model":"chat-model","api_base":"https://host.test/v1"}"#,
    );
    let prepared = chat(slug, &selected, CHAT, false);
    assert!(prepared.http.headers.get("authorization").is_none());
}

#[test]
fn no_environment_the_litellm_api_key_still_reaches_a_moonshot_chat() {
    let selected = deployment(
        "litellm_settings:\n  api_key: global-key\n",
        &[("MOONSHOT_API_KEY", "env-secret")],
        r#"{"model":"kimi-k2","api_base":"https://moonshot.test/v1"}"#,
    );
    let prepared = chat("moonshot", &selected, CHAT, false);
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer global-key"
    );
}
