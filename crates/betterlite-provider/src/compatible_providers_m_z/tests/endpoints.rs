#![cfg(test)]

use super::{chat, deployment, embedding};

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

#[rstest::rstest]
#[case::maritalk("maritalk", "MARITALK_API_KEY")]
#[case::ovhcloud("ovhcloud", "OVHCLOUD_API_KEY")]
fn chat_key_uses_environment_before_the_shared_fallback(
    #[case] slug: &str,
    #[case] variable: &str,
) {
    let source = "litellm_settings: {api_key: shared, api_base: https://common.test/v1}";
    let params = r#"{"model":"test-model"}"#;
    let message = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
    let env = deployment(source, &[(variable, "env")], params);
    let from_env = chat(slug, &env, message, false);
    assert_eq!(from_env.http.headers["authorization"], "Bearer env");
    assert_eq!(
        from_env.http.url.as_str(),
        "https://common.test/v1/chat/completions"
    );
    let global = deployment(source, &[], params);
    let fallback = chat(slug, &global, message, false);
    assert_eq!(fallback.http.headers["authorization"], "Bearer shared");
}

#[rstest::rstest]
#[case::nebius("nebius", "NEBIUS_API_KEY")]
#[case::wandb("wandb", "WANDB_API_KEY")]
#[case::sambanova("sambanova", "SAMBANOVA_API_KEY")]
#[case::ovhcloud("ovhcloud", "OVHCLOUD_API_KEY")]
fn embedding_prefers_explicit_then_shared_credentials(#[case] slug: &str, #[case] variable: &str) {
    let source = "litellm_settings: {api_key: shared, api_base: https://common.test/v1}";
    let environment = [(variable, "env")];
    let input = r#"{"model":"alias","input":"hello"}"#;
    let global = deployment(source, &environment, r#"{"model":"test-model"}"#);
    let fallback = embedding(slug, &global, input);
    assert_eq!(fallback.http.headers["authorization"], "Bearer shared");
    assert_eq!(
        fallback.http.url.as_str(),
        "https://common.test/v1/embeddings"
    );
    let explicit = deployment(
        source,
        &environment,
        r#"{"model":"test-model","api_base":"https://explicit.test/v1","api_key":"explicit"}"#,
    );
    let prepared = embedding(slug, &explicit, input);
    assert_eq!(prepared.http.headers["authorization"], "Bearer explicit");
    assert_eq!(
        prepared.http.url.as_str(),
        "https://explicit.test/v1/embeddings"
    );
}

#[test]
fn sambanova_uses_its_default_embedding_endpoint() {
    let selected = deployment("", &[], r#"{"model":"test-model","api_key":"key"}"#);
    let prepared = embedding(
        "sambanova",
        &selected,
        r#"{"model":"alias","input":"hello"}"#,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://api.sambanova.ai/v1/embeddings"
    );
}

#[test]
fn ovhcloud_omits_global_headers_without_context() {
    let selected = deployment(
        "litellm_settings:\n  headers: {x-private: global}\n",
        &[],
        r#"{"model":"ovh-model","api_key":"explicit"}"#,
    );
    let prepared = chat(
        "ovhcloud",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert!(!prepared.http.headers.contains_key("x-private"));
    assert_eq!(
        prepared.http.url.as_str(),
        "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1/chat/completions"
    );
}

#[test]
fn wandb_chat_uses_its_environment() {
    let selected = deployment(
        "",
        &[
            ("WANDB_API_KEY", "wandb-key"),
            ("WANDB_API_BASE", "https://wandb.test/v1"),
        ],
        r#"{"model":"wandb-model"}"#,
    );
    let prepared = chat(
        "wandb",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://wandb.test/v1/chat/completions"
    );
    assert_eq!(prepared.http.headers["authorization"], "Bearer wandb-key");
}

#[test]
fn ovhcloud_embedding_does_not_read_the_chat_key() {
    let selected = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n",
        &[("OVHCLOUD_API_BASE", "https://ovh.test/v1")],
        r#"{"model":"embed-model"}"#,
    );
    let prepared = embedding(
        "ovhcloud",
        &selected,
        r#"{"model":"alias","input":"hello"}"#,
    );
    assert_eq!(prepared.http.url.as_str(), "https://ovh.test/v1/embeddings");
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer None"
    );
    let from_environment = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n",
        &[
            ("OVHCLOUD_API_KEY", "environment-key"),
            ("OVHCLOUD_API_BASE", "https://ovh.test/v1"),
        ],
        r#"{"model":"embed-model"}"#,
    );
    let environment_prepared = embedding(
        "ovhcloud",
        &from_environment,
        r#"{"model":"alias","input":"hello"}"#,
    );
    assert_eq!(
        environment_prepared
            .http
            .headers
            .get("authorization")
            .unwrap(),
        "Bearer environment-key"
    );
}
