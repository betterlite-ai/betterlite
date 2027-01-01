#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::prompt_hook_dispatch::{CompatibleLoggerFactory as _, PromptCheckError};
use betterlite_logging::callback_logger::resolver::LoggerResolver as _;
use betterlite_logging::humanloop::logger::HumanloopError;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{PromptIgnoreFlags, PromptParams};
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPromptRequest, PromptOrchestrationError,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use indexmap::IndexMap;
use rstest::rstest;
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::{INIT_ERROR, PromptLoggerFactory};
use crate::health_readiness::tests::support::capture_logs;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

const REPOSITORIES: &str = "litellm_settings:\n  global_gitlab_config:\n    project: group/prompts\n    access_token: glpat-test\n  global_bitbucket_config:\n    workspace: team\n    repository: prompts\n    access_token: bb-test\n";
const UNREACHABLE: &str = "litellm_settings:\n  global_gitlab_config:\n    project: group/prompts\n    access_token: glpat-test\n    base_url: http://127.0.0.1:9/api/v4\n  global_bitbucket_config:\n    workspace: team\n    repository: prompts\n    access_token: bb-test\n    \"\": http://127.0.0.1:9/2.0\n";
const CACHE_POINT: &str = r#"{"cache_control_injection_points": [{"location": "message", "role": "user", "index": null, "control": null, "_litellm_openai_dialect": false}]}"#;

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

// LANGFUSE_MOCK keeps the Langfuse arm off the network
fn factory(source: &str) -> PromptLoggerFactory {
    let config = loaded(source);
    factory_over(&config, &state_for(&config))
}

fn factory_over(config: &Config, state: &ServerState) -> PromptLoggerFactory {
    let environment = BTreeMap::from([("LANGFUSE_MOCK".to_owned(), "true".to_owned())]);
    let catalog_inputs = CatalogInputs {
        config: Arc::new(config.clone()),
        http: state.shared.http.clone(),
        env: Arc::new(environment),
        callback_settings: config.sections.callback_settings.callback_settings.clone(),
        tracker: state.shared.http.tracker.clone(),
        shutdown: CancellationToken::new(),
        aws: Arc::new(state.shared.aws_credentials.clone()),
    };
    PromptLoggerFactory::new(
        config,
        &state.shared,
        Arc::new(LitellmAgentResolver),
        catalog_inputs,
    )
}

fn chat_request<'request>(
    model: &'request str,
    prompt_id: Option<&'request str>,
    dynamic: &'request Json,
    non_default_params: PromptParams,
) -> ChatCompletionPromptRequest<'request> {
    ChatCompletionPromptRequest {
        model,
        messages: serde_json::from_str(r#"[{"role": "user", "content": "hi"}]"#).unwrap(),
        non_default_params,
        prompt_id,
        prompt_variables: None,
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

fn names(listed: &[&str]) -> Vec<String> {
    listed.iter().map(|name| (*name).to_owned()).collect()
}

#[rstest]
#[case::litellm_agent("litellm_agent")]
#[case::dotprompt("dotprompt")]
#[case::gitlab("gitlab")]
#[case::bitbucket("bitbucket")]
#[case::humanloop("humanloop")]
#[case::langfuse("langfuse")]
#[case::anthropic_cache_control_hook("anthropic_cache_control_hook")]
#[tokio::test]
async fn each_name_inits_once_and_returns_the_same_arc(#[case] name: &str) {
    let factory = factory(REPOSITORIES);
    let first = factory.init(name).unwrap();
    let again = factory.init(name).unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(first.integration_name(), name);
}

#[rstest]
#[case::gitlab(
    "gitlab",
    "Gitlab configuration not found. Please set litellm.global_gitlab_config first."
)]
#[case::bitbucket(
    "bitbucket",
    "BitBucket configuration not found. Please set litellm.global_bitbucket_config first."
)]
#[tokio::test]
async fn a_repository_without_its_config_logs_litellms_text_and_gives_none(
    #[case] name: &str,
    #[case] message: &str,
) {
    let factory = factory("");
    let (logs, guard) = capture_logs(Level::ERROR);
    assert!(factory.init(name).is_none());
    assert!(factory.init(name).is_none());
    drop(guard);
    let expected = format!("{INIT_ERROR}: {message}");
    assert_eq!(logs.contents().matches(expected.as_str()).count(), 2);
}

#[tokio::test]
async fn a_gitlab_config_without_credentials_logs_and_gives_none() {
    let factory = factory("litellm_settings:\n  global_gitlab_config: {}\n");
    let (logs, guard) = capture_logs(Level::ERROR);
    assert!(factory.init("gitlab").is_none());
    drop(guard);
    assert!(logs.contents().contains(INIT_ERROR));
}

#[tokio::test]
async fn configured_keeps_list_order_and_skips_names_without_a_prompt_role() {
    let factory = factory(REPOSITORIES);
    let listed = names(&[
        "langfuse",
        "bitbucket",
        "prometheus",
        "humanloop",
        "dotprompt",
        "litellm_agent",
        "anthropic_cache_control_hook",
        "gitlab",
        "bitbucket",
        "not_a_callback",
    ]);
    let managers = factory.configured(&listed);
    let integrations: Vec<&str> = managers
        .iter()
        .map(|manager| manager.integration_name())
        .collect();
    assert_eq!(
        integrations,
        [
            "bitbucket",
            "dotprompt",
            "anthropic_cache_control_hook",
            "gitlab"
        ]
    );
    let gitlab = factory.init("gitlab").unwrap();
    assert!(Arc::ptr_eq(managers.last().unwrap(), &gitlab));
}

#[tokio::test]
async fn configured_skips_a_repository_whose_init_fails() {
    let factory = factory("");
    let managers = factory.configured(&names(&["gitlab", "dotprompt", "bitbucket"]));
    let integrations: Vec<&str> = managers
        .iter()
        .map(|manager| manager.integration_name())
        .collect();
    assert_eq!(integrations, ["dotprompt"]);
}

#[rstest]
#[case::logger_name("prometheus")]
#[case::hook_without_a_prompt_role("vector_store_pre_call_hook")]
#[case::unknown("not_a_callback")]
#[case::empty("")]
#[case::model_with_a_prefix("dotprompt/gpt-4o")]
#[tokio::test]
async fn a_name_without_an_arm_stays_none(#[case] name: &str) {
    assert!(factory(REPOSITORIES).init(name).is_none());
}

#[tokio::test]
async fn known_callbacks_are_the_custom_logger_literal() {
    let factory = factory("");
    assert_eq!(factory.known_callbacks(), KNOWN_CALLBACKS.as_slice());
}

#[rstest]
#[case::humanloop("humanloop")]
#[case::dotprompt("dotprompt")]
#[case::gitlab("gitlab")]
#[case::bitbucket("bitbucket")]
#[tokio::test]
async fn a_prompt_manager_name_builds_a_do_nothing_logger(#[case] name: &str) {
    let state = state_for(&loaded(""));
    let logger = state
        .callback_loggers
        .resolve(name, &BTreeMap::new())
        .unwrap()
        .unwrap();
    assert_eq!(logger.callback_name(), name);
}

#[tokio::test]
async fn humanloop_runs_only_its_sync_hook() {
    let factory = factory("");
    let humanloop = factory.init("humanloop").unwrap();
    let dynamic = Json::Object(IndexMap::new());
    let Err(PromptOrchestrationError::Compile { prompt_id, source }) = humanloop
        .get_chat_completion_prompt(chat_request("gpt-4o", None, &dynamic, IndexMap::new()))
        .await
    else {
        panic!("Humanloop's sync hook needs a prompt id");
    };
    assert_eq!(prompt_id, "None");
    assert!(matches!(source, PromptFactoryError::Humanloop(_)));
    let handed_back = humanloop
        .async_completion_prompt(chat_request("gpt-4o", None, &dynamic, IndexMap::new()))
        .await
        .unwrap();
    assert_eq!(handed_back.model, "gpt-4o");
    assert_eq!(
        handed_back.messages,
        chat_request("gpt-4o", None, &dynamic, IndexMap::new()).messages
    );
    assert!(
        !humanloop
            .should_run(Some("prompt-1"), None, &dynamic)
            .unwrap()
    );
}

// the arm builds over Shared.live_secrets, so the manager installed there answers the key read
#[tokio::test]
async fn humanloop_reads_its_key_through_the_shared_live_secrets() {
    let config = loaded("");
    let state = state_for(&config);
    let reader = Arc::new(RecordingReader::default());
    let installed = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["HUMANLOOP_API_KEY".to_owned()]),
        Arc::default(),
    );
    let manager = installed.lookup.manager.read().unwrap().clone();
    *state.shared.live_secrets.lookup.manager.write().unwrap() = manager;
    let factory = factory_over(&config, &state);
    let humanloop = factory.init("humanloop").unwrap();
    let dynamic = Json::Object(IndexMap::new());
    let Err(PromptOrchestrationError::Compile { source, .. }) = humanloop
        .get_chat_completion_prompt(chat_request("gpt-4o", None, &dynamic, IndexMap::new()))
        .await
    else {
        panic!("Humanloop's sync hook needs a prompt id");
    };
    assert!(matches!(
        source,
        PromptFactoryError::Humanloop(HumanloopError::MissingPromptId)
    ));
    assert_eq!(*reader.reads.lock().unwrap(), ["HUMANLOOP_API_KEY"]);
}

#[tokio::test]
async fn humanloop_without_an_api_key_hands_the_request_back() {
    let factory = factory("");
    let humanloop = factory.init("humanloop").unwrap();
    let dynamic = Json::Object(IndexMap::new());
    let unchanged = humanloop
        .get_chat_completion_prompt(chat_request(
            "gpt-4o",
            Some("prompt-1"),
            &dynamic,
            IndexMap::new(),
        ))
        .await
        .unwrap();
    assert_eq!(unchanged.model, "gpt-4o");
    assert!(unchanged.non_default_params.is_empty());
}

#[rstest]
#[case::sync_hook(false)]
#[case::async_hook(true)]
#[tokio::test]
async fn langfuse_without_a_prompt_id_hands_the_request_back(#[case] asynchronous: bool) {
    let factory = factory("");
    let langfuse = factory.init("langfuse").unwrap();
    let dynamic = Json::Object(IndexMap::new());
    let request = chat_request("gpt-4o", None, &dynamic, IndexMap::new());
    let unchanged = if asynchronous {
        langfuse.async_completion_prompt(request).await
    } else {
        langfuse.get_chat_completion_prompt(request).await
    }
    .unwrap();
    assert_eq!(unchanged.model, "gpt-4o");
    assert_eq!(
        langfuse.should_run(Some("prompt-1"), None, &dynamic),
        Err(PromptCheckError)
    );
}

#[rstest]
#[case::sync_hook(false)]
#[case::async_hook(true)]
#[tokio::test]
async fn the_cache_control_hook_places_through_its_own_override(#[case] asynchronous: bool) {
    let factory = factory("");
    let hook = factory.init("anthropic_cache_control_hook").unwrap();
    let dynamic = Json::Object(IndexMap::new());
    let params: PromptParams = serde_json::from_str(CACHE_POINT).unwrap();
    let request = chat_request("claude-sonnet-4-5", None, &dynamic, params);
    let placed = if asynchronous {
        hook.async_completion_prompt(request).await
    } else {
        hook.get_chat_completion_prompt(request).await
    }
    .unwrap();
    let marked: Vec<Json> = serde_json::from_str(
        r#"[{"role": "user", "content": "hi", "cache_control": {"type": "ephemeral"}}]"#,
    )
    .unwrap();
    assert_eq!(placed.messages, marked);
    assert!(placed.non_default_params.is_empty());
    assert!(!hook.should_run(Some("prompt-1"), None, &dynamic).unwrap());
}

#[rstest]
#[case::gitlab("gitlab")]
#[case::bitbucket("bitbucket")]
#[tokio::test]
async fn a_failed_repository_fetch_widens_into_the_factory_error(#[case] name: &str) {
    let factory = factory(UNREACHABLE);
    let manager = factory.init(name).unwrap();
    let dynamic = Json::Object(IndexMap::new());
    let Err(PromptOrchestrationError::Compile { source, .. }) = manager
        .get_chat_completion_prompt(chat_request(
            "gpt-4o",
            Some("welcome"),
            &dynamic,
            IndexMap::new(),
        ))
        .await
    else {
        panic!("no repository answers on the discard port");
    };
    let widened = match source {
        PromptFactoryError::GitLab(_) => "gitlab",
        PromptFactoryError::BitBucket(_) => "bitbucket",
        PromptFactoryError::Dotprompt(_)
        | PromptFactoryError::Humanloop(_)
        | PromptFactoryError::Langfuse(_)
        | PromptFactoryError::Generic(_)
        | PromptFactoryError::Admission(_)
        | PromptFactoryError::Worker(_)
        | PromptFactoryError::CacheControl(_) => "another manager",
    };
    assert_eq!(widened, name);
}
