#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::request::Request;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};

use super::provenance::named_request;
use super::{answering, attempt, live_state, target};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{install_router, state_from};

// azure_ai resolves with the selected row's api_base, so only an OpenAI model leaves for the Azure OpenAI handler
#[tokio::test]
async fn azure_ai_override_base() {
    let keyed = ", api_base: 'BASE', api_key: trusted";
    let azure = azure_ai_override_sent("openai/*", "gpt-4o", keyed, &[]).await;
    let qualified = "POST /openai/deployments/openai/gpt-4o/chat/completions";
    assert!(azure.line.starts_with(qualified), "{}", azure.line);
    let kept = azure_ai_override_sent("openai/*", "m", keyed, &[]).await;
    let line = kept.line;
    assert!(line.starts_with("POST /"), "{line}");
    assert!(!line.contains("/openai/deployments/"), "{line}");
    assert!(kept.body.contains(r#""model":"openai/m""#), "{}", kept.body);
    // an azure_ai row stays azure_ai without a base, so only the row's base reaches the Azure OpenAI handler
    let own = azure_ai_override_sent("azure_ai/*", "azure_ai/gpt-4o", keyed, &[]).await;
    let deployment = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(own.line.starts_with(deployment), "{}", own.line);
}

// The rebuilt row resolves azure_ai again, so AZURE_AI_API_KEY and AZURE_AI_API_BASE fill what the row leaves out, and a row key still wins.
#[tokio::test]
async fn azure_ai_override_keeps_the_environment_credentials() {
    let deployment = "POST /openai/deployments/openai/gpt-4o/chat/completions";
    let key = ("AZURE_AI_API_KEY", "azure-ai-env-key");
    let keyless = azure_ai_override_sent("openai/*", "gpt-4o", ", api_base: 'BASE'", &[key]).await;
    assert!(keyless.line.starts_with(deployment), "{}", keyless.line);
    let signed = keyless.head.to_ascii_lowercase();
    assert!(signed.contains("api-key: azure-ai-env-key"), "{signed}");
    let environment = [("AZURE_AI_API_BASE", "BASE"), key];
    let baseless =
        azure_ai_override_sent("openai/*", "gpt-4o", ", api_key: trusted", &environment).await;
    assert!(baseless.line.starts_with(deployment), "{}", baseless.line);
    let row_signed = baseless.head.to_ascii_lowercase();
    assert!(row_signed.contains("api-key: trusted"), "{row_signed}");
}

#[tokio::test]
async fn azure_ai_override_supplies_the_key_on_an_azure_wildcard() {
    let params = ", custom_llm_provider: azure, api_base: 'BASE'";
    let env = [("AZURE_AI_API_KEY", "override-key")];
    let sent = azure_ai_override_sent("*", "gpt-4o", params, &env).await;
    let deployment = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(sent.line.starts_with(deployment), "{}", sent.line);
    let signed = sent.head.to_ascii_lowercase();
    assert!(signed.contains("api-key: override-key"), "{signed}");
}

// BASE in the row's params and in the environment stands for the row's mock origin.
async fn azure_ai_override_sent(
    backend: &str,
    requested: &str,
    params: &str,
    environment: &[(&str, &str)],
) -> Request {
    let row = answering();
    let caller = answering();
    let base = format!("http://{}", row.address);
    let row_params = params.replace("BASE", &base);
    // The router cannot infer the openai/* group for the unknown model m.
    let source = format!(
        "litellm_settings: {{api_version: '2024-06-01'}}
router_settings: {{model_group_alias: {{m: openai/m}}}}
model_list:
  - model_name: '{backend}'
    litellm_params: {{model: '{backend}', ssl_verify: false{row_params}}}"
    );
    let variables: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.replace("BASE", &base)))
        .collect();
    let state = live_state(&source, &variables);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request(requested);
    let caller_base = Json::Text(format!("http://{}", caller.address));
    request.insert("api_base".to_owned(), caller_base);
    let provider = Json::Text("azure_ai".to_owned());
    request.insert("custom_llm_provider".to_owned(), provider);
    router.acompletion(request, None, None).await.unwrap();
    assert!(matches!(caller.finish(), Err(FixtureError::NoRequest)));
    row.finish().unwrap()
}

// get_llm_provider reads the current model sets on every call, so a startup azure_ai row renames without a caller override.
#[tokio::test]
async fn azure_ai_startup_rows_follow_the_model_sets() {
    let pattern = "azure_ai/*";
    let (wildcard, _) = startup_sent(pattern, pattern, "azure_ai/gpt-4o").await;
    let azure = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(wildcard.line.starts_with(azure), "{}", wildcard.line);
}

#[tokio::test]
async fn wildcard_backend_uses_the_captured_provider() {
    let (azure, _) = startup_sent("alias/*", "*", "alias/azure_ai/gpt-4o").await;
    let path = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(azure.line.starts_with(path), "{}", azure.line);
    let (ai21, provider) = startup_sent("alias/*", "*", "alias/ai21/jamba-1.5-mini").await;
    assert_eq!(provider.as_deref(), Some("ai21_chat"));
    assert!(ai21.head.to_ascii_lowercase().contains("bearer ai21-key"));
    assert!(ai21.body.contains(r#""model":"jamba-1.5-mini""#));
}

#[tokio::test]
async fn excess_captures_replace_the_implicit_provider() {
    let (sent, provider) = startup_sent("openai/*-*", "azure_ai/*", "openai/gpt-4o").await;
    assert_eq!(provider.as_deref(), Some("openai"));
    assert!(sent.head.to_ascii_lowercase().contains("bearer openai-key"));
    assert_eq!(sent.line, "POST /chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""model":"gpt-4o""#));
}

#[tokio::test]
async fn excess_captures_preserve_the_inferred_ai21_chat_provider() {
    let (sent, provider) = startup_sent("jamba-*-*", "ai21/*", "jamba-1.5-mini").await;
    assert_eq!(provider.as_deref(), Some("ai21_chat"));
    assert!(sent.head.to_ascii_lowercase().contains("bearer ai21-key"));
    assert_eq!(sent.line, "POST /chat/completions HTTP/1.1");
    assert!(sent.body.contains(r#""model":"jamba-1.5-mini""#));
}

#[tokio::test]
async fn azure_ai_rename_strips_only_one_provider_prefix() {
    let model = "azure_ai/azure_ai/gpt-4o";
    let (sent, _) = startup_sent("azure_ai/*", "azure_ai/*", model).await;
    let deployment = "POST /openai/deployments/azure_ai/gpt-4o/chat/completions";
    assert!(sent.line.starts_with(deployment), "{}", sent.line);
    let keyed = ", api_base: 'BASE', api_key: trusted";
    let explicit = azure_ai_override_sent("azure_ai/*", model, keyed, &[]).await;
    assert!(explicit.line.starts_with(deployment), "{}", explicit.line);
}

async fn startup_sent(group: &str, row: &str, requested: &str) -> (Request, Option<String>) {
    let upstream = answering();
    let source = format!(
        "litellm_settings: {{api_version: '2024-06-01'}}
model_list:
  - model_name: '{group}'
    litellm_params: {{model: '{row}', ssl_verify: false, api_base: 'http://{}'}}",
        upstream.address
    );
    let env = BTreeMap::from([
        ("AZURE_AI_API_KEY".to_owned(), "azure-ai-key".to_owned()),
        ("AI21_API_KEY".to_owned(), "ai21-key".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "openai-key".to_owned()),
    ]);
    let state = live_state(&source, &env);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    router
        .acompletion(named_request(requested), Some(&handle), None)
        .await
        .unwrap();
    let provider = handle.state.lock().unwrap().custom_llm_provider.clone();
    (upstream.finish().unwrap(), provider)
}

// Unrelated providers must keep the startup row and its limits.
#[tokio::test]
async fn startup_pattern_resolves_again_only_for_azure_ai_and_ai21() {
    let kept = pattern_pick("cohere", "cohere/command-r-08-2024");
    let cohere = "cohere/command-r-08-2024".to_owned();
    assert_eq!(kept.provider, Provider::Unsupported { model: cohere });
    assert_eq!(kept.rpm, 7);
    let completion = pattern_pick("ai21", "ai21/j2-light");
    assert_eq!(completion.rpm, 7);
    let renamed = pattern_pick("ai21", "ai21/jamba-1.5-mini");
    let chat = "ai21_chat/jamba-1.5-mini".to_owned();
    assert_eq!(renamed.provider, Provider::Unsupported { model: chat });
}

// A pattern call that names the row's own provider resolves to the same adapter, so the startup row and its limits serve it.
#[tokio::test]
async fn startup_pattern_keeps_its_row_for_its_own_provider() {
    let source = "model_list:
  - model_name: 'openai/*'
    model_info: {id: pinned}
    litellm_params: {model: 'openai/*', custom_llm_provider: openai, api_key: trusted, rpm: 7}";
    let state = state_from(source, &BTreeMap::new());
    let request = attempt(r#","model_info":{"id":"pinned"},"custom_llm_provider":"openai""#);
    assert_eq!(target(&state).picker.pick(&request).unwrap().rpm, 7);
}

fn pattern_pick(provider: &str, requested: &str) -> ChatDeployment {
    let source = format!(
        "model_list:
  - model_name: '{provider}/*'
    model_info: {{id: pattern}}
    litellm_params: {{model: '{provider}/*', api_key: trusted, rpm: 7}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let mut request = attempt(r#","model_info":{"id":"pattern"}"#);
    request.insert("model".to_owned(), Json::Text(requested.to_owned()));
    target(&state).picker.pick(&request).unwrap()
}
