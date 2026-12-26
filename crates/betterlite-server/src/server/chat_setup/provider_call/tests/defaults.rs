use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_provider::operation::{ChatOperation, OperationRequest};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use crate::server::chat_setup::chat_executor;
use crate::state::azure_runtime;

// _complete_aiohttp_openai fills an absent base and key from litellm.api_base, OPENAI_BASE_URL, OPENAI_API_BASE and the /v1 host, and from OPENAI_API_KEY
#[rstest]
#[case::aiohttp_without_a_base_or_key(
    "aiohttp_openai/up",
    true,
    "http://127.0.0.1:1/chat/completions",
    "Bearer env-key"
)]
#[case::aiohttp_custom_provider_without_a_base_or_key(
    "up, custom_llm_provider: aiohttp_openai",
    true,
    "http://127.0.0.1:1/chat/completions",
    "Bearer env-key"
)]
#[case::aiohttp_without_the_environment(
    "aiohttp_openai/up",
    false,
    "https://api.openai.com/v1/chat/completions",
    "Bearer None"
)]
fn provider_framework_tests_behavior(
    #[case] model: &str,
    #[case] with_environment: bool,
    #[case] url: &str,
    #[case] authorization: &str,
) {
    let source = format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: {model}}}, model_info: {{id: dep-1}}}}\n"
    );
    let given = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "OPENAI_BASE_URL".to_owned(),
            "http://127.0.0.1:1".to_owned(),
        ),
    ]);
    let environment = if with_environment {
        given
    } else {
        BTreeMap::new()
    };
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(3)).unwrap();
    let resolved = executor.deployments.first().unwrap();
    let azure = Arc::new(azure_runtime::build(&config));
    let provider = Provider::from_deployment(resolved, &azure).unwrap();
    let inputs = Deployment::from_chat(resolved);
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: inputs.model.clone(),
        request: ChatRequest::parse(br#"{"model":"g","messages":[]}"#).unwrap(),
        control: ControlOptions::default(),
    }));
    let PreparedRequest::Chat(chat) = provider
        .prepare(&operation, &inputs, &executor.catalog)
        .unwrap()
    else {
        panic!("a buffered chat prepares the chat request");
    };
    assert_eq!(chat.http.url.as_str(), url);
    assert_eq!(
        chat.http.headers.get("authorization").unwrap(),
        authorization
    );
}
