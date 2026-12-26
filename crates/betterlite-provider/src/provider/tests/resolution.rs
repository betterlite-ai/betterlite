use betterlite_openai::chat::deployment::Provider as DeploymentProvider;

use crate::aiohttp_openai_dispatch::AiohttpOpenAi;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

use super::{azure_composition, listed};

#[test]
fn provider_framework_tests_behavior() {
    let composition = azure_composition();
    let openai =
        Provider::from_deployment(&listed("openai/up", "http://127.0.0.1:9/v1"), &composition)
            .expect("openai resolves");
    assert_eq!(openai.name(), "openai");
    let aiohttp = Provider::from_deployment(
        &listed("aiohttp_openai/up", "http://127.0.0.1:9"),
        &composition,
    )
    .expect("aiohttp resolves");
    assert!(matches!(aiohttp, Provider::AiohttpOpenAi(AiohttpOpenAi)));
    let azure = Provider::from_deployment(&listed("azure/up", "http://127.0.0.1:9"), &composition)
        .expect("azure resolves to its stub");
    assert_eq!(azure.name(), "azure");

    let prefixed = listed("aiohttp_openai/org/up", "http://127.0.0.1:9");
    assert_eq!(Deployment::from_chat(&prefixed).model, "org/up");
    let mut organisation = listed("azure/up", "http://127.0.0.1:9");
    organisation.provider = DeploymentProvider::Unsupported {
        model: String::from("meta/llama"),
    };
    // the JSON registry answers meta first, and LiteLLM's compatible path hands the provider the model after the slug: https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/get_llm_provider_logic.py#L593-L594
    assert_eq!(Deployment::from_chat(&organisation).model, "llama");
}
