#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{PromptIgnoreFlags, PromptParams};
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPromptRequest;
use indexmap::IndexMap;
use tokio_util::sync::CancellationToken;

use crate::app::callbacks::catalog::prompt_factory::PromptLoggerFactory;
use crate::routes::tests::state_for;

fn factory_for(source: &str) -> PromptLoggerFactory {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    let catalog_inputs = CatalogInputs {
        config: Arc::new(config.clone()),
        http: state.shared.http.clone(),
        env: Arc::new(BTreeMap::<String, String>::new()),
        callback_settings: BTreeMap::new(),
        tracker: state.shared.http.tracker.clone(),
        shutdown: CancellationToken::new(),
        aws: Arc::new(state.shared.aws_credentials.clone()),
    };
    PromptLoggerFactory::new(
        &config,
        &state.shared,
        Arc::new(LitellmAgentResolver),
        catalog_inputs,
    )
}

fn greeting_request<'request>(
    dynamic: &'request Json,
    variables: &'request PromptParams,
) -> ChatCompletionPromptRequest<'request> {
    ChatCompletionPromptRequest {
        model: "gpt-4o",
        messages: serde_json::from_str(r#"[{"role": "user", "content": "and you?"}]"#).unwrap(),
        non_default_params: IndexMap::new(),
        prompt_id: Some("greeting"),
        prompt_variables: Some(variables),
        dynamic_callback_params: dynamic,
        prompt_spec: None,
        prompt_label: None,
        prompt_version: None,
        ignore_flags: PromptIgnoreFlags {
            model: false,
            optional_params: false,
        },
    }
}

// the file is written after the manager exists, so only a lazy read of the configured directory finds it
#[tokio::test]
async fn directory_reaches_factory() {
    let directory = tempfile::tempdir().unwrap();
    let source = format!(
        "litellm_settings:\n  callbacks: [dotprompt]\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    );
    let factory = factory_for(&source);
    let managers = factory.configured(&["dotprompt".to_owned()]);
    let [manager] = managers.as_slice() else {
        panic!("dotprompt builds one manager");
    };
    fs::write(
        directory.path().join("greeting.prompt"),
        "---\nmodel: gpt-4\n---\nHi {{ name }}",
    )
    .unwrap();
    let dynamic = Json::Object(IndexMap::new());
    assert!(
        manager
            .should_run(Some("greeting"), None, &dynamic)
            .unwrap()
    );
    let variables: PromptParams = serde_json::from_str(r#"{"name": "Ada"}"#).unwrap();
    let compiled = manager
        .async_completion_prompt(greeting_request(&dynamic, &variables))
        .await
        .unwrap();
    let rendered = serde_json::to_string(&compiled.messages).unwrap();
    assert!(rendered.contains("Hi Ada"), "{rendered}");
    assert!(rendered.contains("and you?"), "{rendered}");
}

#[tokio::test]
async fn an_unset_directory_reads_no_files() {
    let factory = factory_for("litellm_settings:\n  callbacks: [dotprompt]\n");
    let managers = factory.configured(&["dotprompt".to_owned()]);
    let [manager] = managers.as_slice() else {
        panic!("dotprompt builds one manager");
    };
    let dynamic = Json::Object(IndexMap::new());
    assert!(
        !manager
            .should_run(Some("greeting"), None, &dynamic)
            .unwrap()
    );
}
