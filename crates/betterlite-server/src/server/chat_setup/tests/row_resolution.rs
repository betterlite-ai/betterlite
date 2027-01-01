use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::decisions::{DecisionsArgs, DecisionsEntryError};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::decisions::call::error::PrepareError;
use betterlite_provider::provider::Provider as Dispatch;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::ANSWER;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::decisions::server_decisions;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::routes::tests::snapshot_over;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::azure_runtime;

const ENTRY: &str = "model_list:\n  - model_name: vendor\n    model_info:\n      id: vendor-one\n    litellm_params:\n      model: vendor-model\n      custom_llm_provider: openai\n      api_base: http://vendor.example/v1\n      api_key: k\n      drop_params: true\n      additional_drop_params: [logit_bias]\n      temperature: 0.3\n";
const ENTRY_PARAMS: &str = r#"{"model":"vendor-model","custom_llm_provider":"openai","api_base":"http://vendor.example/v1","api_key":"k","drop_params":true,"additional_drop_params":["logit_bias"],"temperature":0.3}"#;
const DATABASE_PARAMS: &str = r#"{"model":"openai/gpt-4o-mini","api_base":"http://db.example/v1","api_key":"db-key","drop_params":true,"messages":[{"role":"user","content":"hi"}]}"#;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(ENTRY)
    .unwrap()
}

fn executor(config: &Config) -> ChatExecutor {
    chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap()
}

fn rows(config: &Config, executor: &ChatExecutor) -> RowInputs {
    RowInputs::new(
        config,
        BTreeMap::new(),
        Arc::clone(&executor.model_cost),
        Arc::new(azure_runtime::build(config)),
    )
}

fn params(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

// a database row as the router holds it: its own id and group, outside config.model_list
fn database_row() -> ModelDeployment {
    ModelDeployment {
        model_name: String::from("db-group"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(String::from("openai/gpt-4o-mini")),
            api_base: Some(String::from("http://db.example/v1")),
            api_key: Some(SecretString::from(String::from("db-key"))),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo {
            id: Some(String::from("db-row")),
            access_groups: Vec::new(),
        },
    }
}

fn assert_same(startup: &ChatDeployment, row: &ChatDeployment) {
    assert_eq!(row.provider, startup.provider);
    assert_eq!(row.model_id, startup.model_id);
    assert_eq!(row.model_group, startup.model_group);
    assert_eq!(row.api_base, startup.api_base);
    assert_eq!(row.endpoint, startup.endpoint);
    assert_eq!(row.drop_policy, startup.drop_policy);
    assert_eq!(row.request_params, startup.request_params);
}

#[test]
fn a_config_entry_resolves_through_the_moved_function_as_before() {
    let config = config();
    let chat = executor(&config);
    let [startup] = chat.deployments.as_slice() else {
        panic!("the one entry starts");
    };
    assert_eq!(
        startup.provider,
        Provider::OpenAi {
            model: String::from("vendor-model")
        }
    );
    assert_eq!(startup.drop_policy.drop_params, Some(true));
    assert_eq!(
        startup.drop_policy.additional_drop_params,
        vec![String::from("logit_bias")]
    );
    assert!(startup.request_params.temperature.is_some());
    let resolved = rows(&config, &chat)
        .resolve(&config.model_list[0], &params(ENTRY_PARAMS))
        .unwrap();
    assert_same(startup, &resolved);
}

#[test]
fn a_database_row_resolves_with_its_drop_params_and_api_base() {
    let config = config();
    let chat = executor(&config);
    let resolved = rows(&config, &chat)
        .resolve(&database_row(), &params(DATABASE_PARAMS))
        .unwrap();
    assert_eq!(resolved.model_id, "db-row");
    assert_eq!(resolved.model_group, "db-group");
    assert_eq!(resolved.drop_policy.drop_params, Some(true));
    assert!(resolved.api_base.starts_with("http://db.example/v1"));
    assert_eq!(
        resolved
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("db-key"))
    );
    assert_eq!(
        resolved.provider,
        Provider::OpenAi {
            model: String::from("gpt-4o-mini")
        }
    );
}

const MODEL_SET_ROWS: [&str; 6] = [
    r#"{"model":"azure_ai/gpt-4o","api_base":"https://res.openai.azure.com/"}"#,
    r#"{"model":"gpt-4o","custom_llm_provider":"azure_ai","api_base":"https://res.openai.azure.com/"}"#,
    r#"{"model":"azure_ai/gpt-4o","api_base":"https://res.services.ai.azure.com/models"}"#,
    r#"{"model":"azure_ai/m","api_base":"https://res.openai.azure.com/"}"#,
    r#"{"model":"ai21/jamba-1.5-mini"}"#,
    r#"{"model":"ai21/j2-light"}"#,
];

fn assert_model_set_slugs(deployments: &[ChatDeployment]) {
    let slugs: Vec<&str> = deployments.iter().map(Dispatch::slug).collect();
    assert_eq!(
        slugs,
        [
            "azure",
            "azure",
            "azure_ai",
            "azure_ai",
            "ai21_chat",
            "ai21"
        ]
    );
    let azure = Provider::Unsupported {
        model: String::from("azure/gpt-4o"),
    };
    let [prefixed, explicit, _, _, jamba, _] = deployments else {
        panic!("expected six model set deployments");
    };
    assert_eq!(prefixed.provider, azure);
    assert_eq!(explicit.provider, azure);
    assert_eq!(jamba.api_base, "https://api.ai21.com/studio/v1");
    let jamba_key = jamba
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    assert_eq!(jamba_key, Some(String::from("ai21-env-key")));
}

// startup rows and rows resolved after startup both read the cost map's model sets
#[test]
fn model_set_rows() {
    let entries = MODEL_SET_ROWS.map(|row| format!("  - {{model_name: m, litellm_params: {row}}}"));
    let lookup = BTreeMap::new();
    let source = format!("model_list:\n{}", entries.join("\n"));
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let environment =
        BTreeMap::from([(String::from("AI21_API_KEY"), String::from("ai21-env-key"))]);
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    assert_model_set_slugs(&chat.deployments);
    let azure = Arc::new(azure_runtime::build(&config));
    let rows = RowInputs::new(&config, environment, Arc::clone(&chat.model_cost), azure);
    let resolved: Vec<ChatDeployment> = config
        .model_list
        .iter()
        .zip(MODEL_SET_ROWS)
        .map(|(row, text)| rows.resolve(row, &params(text)).unwrap())
        .collect();
    assert_model_set_slugs(&resolved);
}

#[rstest]
#[case::before_reload("azure_ai/later-model", "azure_ai", false, None, None)]
#[case::new_member("azure_ai/later-model", "azure_ai", true, None, Some("later-model"))]
#[case::caller_selects_azure(
    "azure_ai/later-model",
    "azure_ai",
    true,
    Some("azure"),
    Some("azure_ai/later-model")
)]
#[case::already_renamed(
    "azure_ai/gpt-4o",
    "azure",
    false,
    Some("azure"),
    Some("azure_ai/gpt-4o")
)]
#[case::caller_selects_azure_ai(
    "openai/gpt-4o",
    "openai",
    false,
    Some("azure_ai"),
    Some("openai/gpt-4o")
)]
#[tokio::test]
async fn fixed_row_rechecks_the_merged_provider(
    #[case] backend: &str,
    #[case] startup: &str,
    #[case] reload: bool,
    #[case] provider: Option<&str>,
    #[case] deployment: Option<&str>,
) {
    let change = provider.map(|name| ("custom_llm_provider", Json::Text(name.to_owned())));
    let params = format!("model: {backend}, api_key: trusted");
    let (sent, _) = fixed_row_sent(&params, startup, reload, change).await;
    let line = sent.line;
    if let Some(model) = deployment {
        let expected = format!("POST /openai/deployments/{model}/chat/completions");
        assert!(line.starts_with(&expected), "{line}");
    } else {
        assert!(!line.contains("/openai/deployments/"), "{line}");
    }
}

#[rstest]
#[case::azure_ai("gpt-4o", "azure_ai", "azure")]
#[case::ai21("jamba-1.5-mini", "ai21", "ai21_chat")]
#[tokio::test]
async fn caller_overrides_a_renamed_bare_row(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] startup: &str,
) {
    let params = format!("model: {model}, custom_llm_provider: {provider}");
    let change = Some(("custom_llm_provider", Json::Text("openai".to_owned())));
    let (sent, selected) = fixed_row_sent(&params, startup, false, change).await;
    assert_eq!(selected.as_deref(), Some("openai"));
    assert_eq!(sent.line, "POST /chat/completions HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer openai-key")
    );
    assert!(sent.body.contains(&format!(r#""model":"{model}""#)));
}

#[rstest]
#[case::renamed("azure_ai/gpt-4o", "production")]
#[case::prefixed_id("azure/gpt-4o", "azure_ai/gpt-4.1")]
#[case::plain_id("azure/gpt-4o", "production")]
#[tokio::test]
async fn deployment_id_replaces_the_fixed_model(#[case] backend: &str, #[case] id: &str) {
    let row = format!("model: {backend}, api_key: trusted");
    let change = Some(("deployment_id", Json::Text(id.to_owned())));
    let (sent, selected) = fixed_row_sent(&row, "azure", false, change).await;
    assert_eq!(selected.as_deref(), Some("azure"));
    let expected = format!("POST /openai/deployments/{id}/chat/completions");
    assert!(sent.line.starts_with(&expected), "{}", sent.line);
    assert_eq!(params(&sent.body)["model"], Json::Text(id.to_owned()));
}

#[tokio::test]
async fn azure_flag_overrides_a_fixed_openai_row() {
    let change = Some(("azure", Json::Bool(true)));
    let row = "model: openai/gpt-4o, api_key: trusted";
    let (sent, _) = fixed_row_sent(row, "openai", false, change).await;
    let expected = "POST /openai/deployments/openai/gpt-4o/chat/completions";
    assert!(sent.line.starts_with(expected), "{}", sent.line);
    assert_eq!(
        params(&sent.body)["model"],
        Json::Text("openai/gpt-4o".to_owned())
    );
}

#[rstest]
#[case::original_provider(None, "ai-key")]
#[case::explicit_azure(Some("azure"), "azure-key")]
#[tokio::test]
async fn bare_row_uses_the_selected_providers_key(
    #[case] provider: Option<&str>,
    #[case] key: &str,
) {
    let params = "model: gpt-4o, custom_llm_provider: azure_ai";
    let change = provider.map(|name| ("custom_llm_provider", Json::Text(name.to_owned())));
    let (sent, _) = fixed_row_sent(params, "azure", false, change).await;
    let expected = "POST /openai/deployments/gpt-4o/chat/completions";
    assert!(sent.line.starts_with(expected), "{}", sent.line);
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains(&format!("api-key: {key}"))
    );
}

async fn fixed_row_sent(
    params: &str,
    startup: &str,
    reload: bool,
    change: Option<(&str, Json)>,
) -> (Request, Option<String>) {
    let headers = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &headers, ANSWER), Duration::ZERO).unwrap();
    let source = format!(
        "litellm_settings: {{api_version: '2024-06-01', azure_key: azure-key}}
model_list:
  - model_name: chat
    litellm_params: {{{params}, api_base: 'http://{}'}}",
        upstream.address
    );
    let env = BTreeMap::from([
        ("AZURE_AI_API_KEY".to_owned(), "ai-key".to_owned()),
        ("AI21_API_KEY".to_owned(), "ai21-key".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "openai-key".to_owned()),
    ]);
    let state = state_from(&source, &env);
    assert_eq!(Dispatch::slug(&state.executor.deployments[0]), startup);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    if reload {
        let later = r#"{"later-model":{"litellm_provider":"openai","mode":"chat"}}"#;
        state.shared.model_cost.store(snapshot_over(later));
    }
    let mut request = chat_request();
    if let Some((field, value)) = change {
        request.insert(field.to_owned(), value);
    }
    let handle = logging(0.0);
    router
        .acompletion(request, Some(&handle), None)
        .await
        .unwrap();
    let selected = handle.state.lock().unwrap().custom_llm_provider.clone();
    (upstream.finish().unwrap(), selected)
}

const ROUTED: &str = "litellm_settings: {api_version: '2024-06-01'}
model_list:
  - {model_name: chat, litellm_params: {model: openai/gpt-4o, api_key: k}}";
const EMBEDDED: &str = r#"{"object":"list","model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#;

// ServerDecisions resolves with the cost map's sets, so an OpenAI model on an Azure OpenAI base becomes azure, which has no Decisions provider
#[tokio::test]
async fn decisions_refuse_azure_ai_renamed_to_azure() {
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let state = state_from(ROUTED, &BTreeMap::new());
    let decisions = server_decisions(&state).unwrap();
    let args = DecisionsArgs {
        model: String::from("azure_ai/gpt-4o"),
        input: Some(Json::Text(String::from("The sky is blue."))),
        questions: Some(
            serde_json::from_str(
                r#"[{"type":"predicate","name":"first","instructions":"Is it true?"}]"#,
            )
            .unwrap(),
        ),
        safety_identifier: None,
        api_key: Some(SecretString::from(String::from("decision-key"))),
        api_base: Some(format!("http://{}", upstream.address)),
        timeout: None,
        custom_llm_provider: None,
        extra_headers: None,
        kwargs: Extra::new(),
    };
    let Err(error) = Box::pin(decisions.send(args, None)).await else {
        panic!("azure answered a decision");
    };
    assert_eq!(error.class().metadata().status_code, 400);
    let DecisionsEntryError::Prepare(PrepareError::UnknownProvider { provider, .. }) = &error
    else {
        panic!("azure is not a Decisions provider: {error}");
    };
    assert_eq!(provider, "azure");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

// A direct embedding falls back to AZURE_AI_API_BASE and AZURE_AI_API_KEY, so an OpenAI embedding model leaves for the Azure OpenAI deployment
#[tokio::test]
async fn direct_embedding_renames_azure_ai_to_azure() {
    let headers = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &headers, EMBEDDED), Duration::ZERO).unwrap();
    let environment = BTreeMap::from([
        (
            String::from("AZURE_AI_API_BASE"),
            format!("http://{}", upstream.address),
        ),
        (
            String::from("AZURE_AI_API_KEY"),
            String::from("azure-ai-env-key"),
        ),
    ]);
    let state = state_from(ROUTED, &environment);
    assert!(install_router(&state, false));
    let request = GenericRequest {
        call_type: String::from("aembedding"),
        args: serde_json::from_str(
            r#"{"model":"azure_ai/text-embedding-3-small","input":"hello"}"#,
        )
        .unwrap(),
        logging: None,
        caller: None,
    };
    let calls = router_calls(&state).unwrap();
    let outcome = calls.embedding.call(request).await.unwrap();
    assert!(matches!(outcome, GenericOutcome::Json(_)));
    let sent = upstream.finish().unwrap();
    let deployment = "POST /openai/deployments/text-embedding-3-small/embeddings";
    assert!(sent.line.starts_with(deployment), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("api-key: azure-ai-env-key"), "{head}");
}
