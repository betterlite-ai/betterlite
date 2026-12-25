use rstest::rstest;

use super::{ChatParams, Fixture, supported};

// each tag the None arm held answers a list for a model of the provider that selects it
#[rstest]
#[case::a2a("my-agent", "a2a")]
#[case::aiohttp_openai("gpt-4o", "aiohttp_openai")]
#[case::amazon_nova("nova-pro-v1", "amazon_nova")]
#[case::anthropic_text("claude-2.1", "anthropic_text")]
#[case::azure_ai_studio("gpt-4o", "azure_ai")]
#[case::azure_anthropic("claude-sonnet-4-5", "azure_ai")]
#[case::azure_model_router("azure-model-router/model-router", "azure_ai")]
#[case::azure_text("gpt-35-turbo-instruct", "azure_text")]
#[case::baseten("my-model", "baseten")]
#[case::bedrock_mantle("openai.gpt-oss-120b", "bedrock_mantle")]
#[case::bytez("google/gemma-3-4b-it", "bytez")]
#[case::cerebras("llama3.1-8b", "cerebras")]
#[case::chatgpt("gpt-4o-mini", "chatgpt")]
#[case::clarifai("openai/chat-completion/models/gpt-4o", "clarifai")]
#[case::codestral_text("codestral-latest", "text-completion-codestral")]
#[case::cohere_v1("v1/command-r", "cohere")]
#[case::cohere_v2("command-r-plus", "cohere_chat")]
#[case::cometapi("gpt-4o", "cometapi")]
#[case::compactifai("compactifai-model", "compactifai")]
#[case::datarobot("datarobot/model", "datarobot")]
#[case::databricks("databricks-dbrx-instruct", "databricks")]
#[case::deepinfra("meta-llama/Meta-Llama-3.1-8B-Instruct", "deepinfra")]
#[case::deepseek("deepseek-chat", "deepseek")]
#[case::edenai("openai/gpt-4o", "edenai")]
#[case::empower("empower-functions", "empower")]
#[case::fal_ai("fal-ai/any-llm", "fal_ai")]
#[case::featherless("featherless-ai/Qwerky-72B", "featherless_ai")]
#[case::friendliai("meta-llama-3.1-8b-instruct", "friendliai")]
#[case::galadriel("llama3.1", "galadriel")]
#[case::gdc("gemini-2.5-pro", "gdc")]
#[case::sap("gpt-4o", "sap")]
#[case::github("gpt-4o", "github")]
#[case::github_copilot("gpt-4o", "github_copilot")]
#[case::gradient_ai("llama3.3-70b-instruct", "gradient_ai")]
#[case::heroku("claude-3-5-haiku", "heroku")]
#[case::huggingface("meta-llama/Llama-3.1-8B-Instruct", "huggingface")]
#[case::hyperbolic("deepseek-ai/DeepSeek-V3", "hyperbolic")]
#[case::watsonx_text("ibm/granite-13b-chat-v2", "watsonx_text")]
#[case::watsonx("ibm/granite-3-8b-instruct", "watsonx")]
#[case::inception("mercury", "inception")]
#[case::inception_text("mercury-coder", "text-completion-inception")]
#[case::json_provider("swiss-ai/apertus-8b-instruct", "publicai")]
#[case::lambda_ai("llama3.1-8b-instruct", "lambda_ai")]
#[case::langflow("my-flow", "langflow")]
#[case::langgraph("agent", "langgraph")]
#[case::litellm_proxy("gpt-4o", "litellm_proxy")]
#[case::meta_llama("Llama-4-Maverick-17B-128E-Instruct-FP8", "meta_llama")]
#[case::maritalk("sabia-3", "maritalk")]
#[case::mistral("mistral-large-latest", "mistral")]
#[case::moonshot("moonshot-v1-8k", "moonshot")]
#[case::morph("morph-v3-large", "morph")]
#[case::nadir("auto", "nadir")]
#[case::nebius("Qwen/Qwen3-235B-A22B", "nebius")]
#[case::novita("deepseek/deepseek-r1", "novita")]
#[case::nscale("meta-llama/Llama-4-Scout-17B-16E-Instruct", "nscale")]
#[case::oci("meta.llama-3.1-405b-instruct", "oci")]
#[case::openai_like("my-model", "openai_like")]
#[case::openai_text("gpt-3.5-turbo-instruct", "text-completion-openai")]
#[case::openrouter("openai/gpt-4o", "openrouter")]
#[case::ovhcloud("Meta-Llama-3_3-70B-Instruct", "ovhcloud")]
#[case::predibase("llama-3-8b", "predibase")]
#[case::ragflow("gpt-4o-mini", "ragflow")]
#[case::replicate("meta/llama-2-70b-chat", "replicate")]
#[case::sagemaker("jumpstart-dft-meta-textgeneration-llama-2-7b", "sagemaker")]
#[case::sagemaker_chat("my-endpoint", "sagemaker_chat")]
#[case::sagemaker_nova("my-nova-endpoint", "sagemaker_nova")]
#[case::sail("sail-model", "sail")]
#[case::sambanova("Meta-Llama-3.1-8B-Instruct", "sambanova")]
#[case::snowflake("claude-3-5-sonnet", "snowflake")]
#[case::v0("v0-1.0-md", "v0")]
#[case::vercel_ai_gateway("openai/gpt-4o", "vercel_ai_gateway")]
#[case::vllm("facebook/opt-125m", "vllm")]
#[case::wandb("openai/gpt-oss-120b", "wandb")]
#[case::xai("grok-3-mini", "xai")]
#[case::zai("glm-4.6", "zai")]
fn every_config_answers_a_list(#[case] model: &str, #[case] provider: &str) {
    let names = supported(model, Some(provider), None);
    assert!(names.is_some_and(|listed| !listed.is_empty()), "{provider}");
}

// the configs and fallback branches with one list for every model come back whole
#[rstest]
#[case::a2a("my-agent", "a2a", &["stream", "temperature", "max_tokens", "top_p"])]
#[case::langgraph("agent", "langgraph", &["stream"])]
#[case::fal_ai("fal-ai/any-llm", "fal_ai", &["reasoning_effort", "temperature", "top_p"])]
#[case::voyage("voyage-3", "voyage", &["encoding_format", "dimensions"])]
#[case::infinity(
    "bge-small-en-v1.5",
    "infinity",
    &["encoding_format", "modality", "dimensions"]
)]
#[case::aleph_alpha(
    "luminous-base",
    "aleph_alpha",
    &[
        "max_tokens",
        "stream",
        "top_p",
        "temperature",
        "presence_penalty",
        "frequency_penalty",
        "n",
        "stop",
    ]
)]
#[case::anyscale(
    "meta-llama/Llama-2-7b-chat-hf",
    "anyscale",
    &[
        "temperature",
        "top_p",
        "stream",
        "max_tokens",
        "stop",
        "frequency_penalty",
        "presence_penalty",
    ]
)]
fn a_fixed_list_comes_back_whole(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] expected: &[&str],
) {
    assert_eq!(
        supported(model, Some(provider), None),
        Some(expected.iter().map(|name| (*name).to_owned()).collect())
    );
}

// a JSON-registry provider drops the tool names when the cost map denies function calling, and adds reasoning_effort for a reasoning model
#[rstest]
#[case::no_function_calling("swiss-ai/apertus-8b-instruct", "publicai", false, false)]
#[case::function_calling("qwen/qwen3-235b-a22b-instruct-2507", "scaleway", true, false)]
#[case::reasoning("deepseek-ai/DeepSeek-R1-0528", "crusoe", false, true)]
fn json_providers_follow_the_cost_map(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] tools: bool,
    #[case] reasoning: bool,
) {
    let names = supported(model, Some(provider), None).unwrap_or_default();
    assert!(names.contains(&"temperature".to_owned()), "{names:?}");
    assert_eq!(names.contains(&"tools".to_owned()), tools, "{names:?}");
    assert_eq!(
        names.contains(&"reasoning_effort".to_owned()),
        reasoning,
        "{names:?}"
    );
}

// two providers whose configs answer the same list: VLLMConfig takes hosted_vllm's, the palm branch AI Studio's
#[rstest]
#[case::vllm("facebook/opt-125m", "vllm", "hosted_vllm")]
#[case::palm("gemini-2.5-flash", "palm", "gemini")]
#[case::bedrock_converse(
    "anthropic.claude-3-5-sonnet-20240620-v1:0",
    "bedrock_converse",
    "bedrock"
)]
fn a_provider_answers_the_list_of_its_twin(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] twin: &str,
) {
    let listed = supported(model, Some(provider), None);
    assert!(listed.is_some());
    assert_eq!(listed, supported(model, Some(twin), None));
}

#[rstest]
#[case::embedding_branch("jina-embeddings-v3", "jina_ai")]
#[case::speech_branch("nova-3", "deepgram")]
#[case::no_branch("gpt-4o", "not-a-provider")]
#[case::unregistered_custom("my-model", "my-gateway")]
fn a_provider_no_chat_branch_names_has_no_list(#[case] model: &str, #[case] provider: &str) {
    assert_eq!(supported(model, Some(provider), None), None);
}

fn with_custom_provider(model: &str, provider: &str, custom: &str) -> Option<Vec<String>> {
    let mut fixture = Fixture::new();
    fixture.names.insert(custom.to_owned());
    let resolution = fixture.resolution();
    let parameters = ChatParams {
        resolution: &resolution,
        cost_map: &fixture.cost_map,
    };
    parameters.supported(model, Some(provider), None)
}

// litellm._custom_providers reach OpenAILikeChatConfig through the CUSTOM chat config
#[test]
fn a_registered_custom_provider_answers_the_openai_like_list() {
    let listed = with_custom_provider("my-model", "my-gateway", "my-gateway");
    assert!(listed.is_some());
    assert_eq!(listed, supported("my-model", Some("openai_like"), None));
}

// the jina_ai branch comes before the custom provider one, so a custom provider of that name still answers None
#[test]
fn an_earlier_branch_keeps_its_name_from_the_custom_providers() {
    assert_eq!(
        with_custom_provider("jina-embeddings-v3", "jina_ai", "jina_ai"),
        None
    );
}
