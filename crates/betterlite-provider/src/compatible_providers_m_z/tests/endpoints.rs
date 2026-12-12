#![cfg(test)]

use super::{chat, deployment};

#[test]
fn maritalk_appends_the_chat_endpoint_without_trimming() {
    let selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[],
        r#"{"model":"sabia","api_base":"https://mock.test/v1/"}"#,
    );
    let prepared = chat(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://mock.test/v1//chat/completions"
    );
}

#[test]
fn moonshot_appends_the_chat_endpoint_without_trimming() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"kimi","api_base":"https://moonshot.test/v1/","api_key":"moonshot-key"}"#,
    );
    let prepared = chat(
        "moonshot",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://moonshot.test/v1//chat/completions"
    );
}

#[test]
fn ovhcloud_trims_its_chat_base_and_falls_back_to_the_default() {
    let selected = deployment(
        "",
        &[("OVHCLOUD_API_KEY", "environment-key")],
        r#"{"model":"ovh-model","api_base":"https://ovh.test/v1/"}"#,
    );
    let prepared = chat(
        "ovhcloud",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://ovh.test/v1/chat/completions"
    );
    let empty_config_base = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n  api_base: \"\"\n",
        &[],
        r#"{"model":"ovh-model"}"#,
    );
    let default_prepared = chat(
        "ovhcloud",
        &empty_config_base,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        default_prepared.http.url.as_str(),
        "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1/chat/completions"
    );
}

#[test]
fn sail_keeps_a_base_that_names_the_chat_endpoint() {
    let selected = deployment(
        "",
        &[("SAIL_API_KEY", "environment-key")],
        r#"{"model":"sail-model","api_base":"https://sail.test/v1/chat/completions"}"#,
    );
    let prepared = chat(
        "sail",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://sail.test/v1/chat/completions"
    );
}
