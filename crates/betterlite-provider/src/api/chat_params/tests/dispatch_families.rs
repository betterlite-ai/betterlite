use rstest::rstest;

use super::supported;

// each tag a dispatch module computes the list for answers it: a name its config lists and one the config leaves out
#[rstest]
#[case::groq("openai/gpt-oss-120b", "groq", "reasoning_effort", "max_retries")]
#[case::fireworks(
    "accounts/fireworks/models/gpt-oss-120b",
    "fireworks_ai",
    "reasoning_history",
    "functions"
)]
#[case::together("openai/gpt-oss-120b", "together_ai", "reasoning_effort", "thinking")]
#[case::cloudflare(
    "@cf/meta/llama-2-7b-chat-int8",
    "cloudflare",
    "max_retries",
    "reasoning_effort"
)]
#[case::perplexity("sonar-reasoning", "perplexity", "web_search_options", "tools")]
#[case::nvidia_nim(
    "meta/llama3-70b-instruct",
    "nvidia_nim",
    "parallel_tool_calls",
    "logit_bias"
)]
#[case::dashscope("qwen-turbo", "dashscope", "reasoning_effort", "user")]
#[case::qwencloud("qwen-plus", "qwencloud", "reasoning_effort", "user")]
#[case::qwen_ai_platform("qwen-max", "qwen_ai_platform", "reasoning_effort", "user")]
#[case::ai21_chat("jamba-1.5-large", "ai21_chat", "seed", "logit_bias")]
#[case::modelscope(
    "Qwen/Qwen2.5-7B-Instruct",
    "modelscope",
    "max_retries",
    "reasoning_effort"
)]
#[case::tencent("minimax-m3", "tencent", "thinking", "user")]
#[case::volcengine("doubao-pro-32k", "volcengine", "thinking", "user")]
#[case::gigachat("GigaChat-2-Pro", "gigachat", "function_call", "seed")]
#[case::minimax("MiniMax-M2", "minimax", "reasoning_split", "reasoning_effort")]
#[case::nlp_cloud("dolphin", "nlp_cloud", "presence_penalty", "seed")]
#[case::hosted_vllm("meta-llama/Llama-3.1-8B-Instruct", "hosted_vllm", "thinking", "user")]
#[case::vllm("facebook/opt-125m", "vllm", "thinking", "user")]
#[case::oobabooga("local-model", "oobabooga", "max_retries", "reasoning_effort")]
#[case::lm_studio("qwen2.5-7b-instruct", "lm_studio", "max_retries", "reasoning_effort")]
#[case::llamafile("LLaMA_CPP", "llamafile", "max_retries", "reasoning_effort")]
#[case::docker_model_runner("ai/smollm2", "docker_model_runner", "max_retries", "reasoning_effort")]
#[case::ollama("llama3", "ollama", "reasoning_effort", "tools")]
#[case::ollama_chat("llama3.1", "ollama_chat", "tools", "logit_bias")]
#[case::triton("my-ensemble", "triton", "max_completion_tokens", "temperature")]
#[case::petals("petals-team/StableBeluga2", "petals", "top_p", "stop")]
fn each_dispatch_family_answers_its_list(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] listed: &str,
    #[case] absent: &str,
) {
    let names = supported(model, Some(provider), None).expect("a dispatch family has a list");
    assert!(names.contains(&listed.to_owned()), "{model}: {names:?}");
    assert!(!names.contains(&absent.to_owned()), "{model}: {names:?}");
}

// the gated names follow the cost map entry the dispatch reads; a Fireworks model with no entry keeps its tools, as get_provider_info defaults function calling on
#[rstest]
#[case::fireworks_tools(
    "accounts/fireworks/models/gpt-oss-120b",
    "fireworks_ai",
    "tools",
    true
)]
#[case::fireworks_entry_without_tools(
    "accounts/fireworks/models/llama-v3p1-8b-instruct",
    "fireworks_ai",
    "tools",
    false
)]
#[case::fireworks_without_entry(
    "accounts/fireworks/models/not-in-the-cost-map",
    "fireworks_ai",
    "tools",
    true
)]
#[case::fireworks_without_entry_tool_choice(
    "accounts/fireworks/models/not-in-the-cost-map",
    "fireworks_ai",
    "tool_choice",
    false
)]
#[case::groq_web_search("openai/gpt-oss-120b", "groq", "web_search_options", true)]
#[case::groq_without_web_search("llama-guard-3-8b", "groq", "web_search_options", false)]
#[case::together_without_reasoning(
    "meta-llama/Llama-3.3-70B-Instruct-Turbo",
    "together_ai",
    "reasoning_effort",
    false
)]
#[case::perplexity_without_reasoning("sonar-medium-chat", "perplexity", "reasoning_effort", false)]
#[case::tencent_without_reasoning("hunyuan-turbos-latest", "tencent", "thinking", false)]
#[case::minimax_reasoning("MiniMax-M2", "minimax", "thinking", true)]
#[case::minimax_without_reasoning("abab6.5s-chat", "minimax", "thinking", false)]
fn gated_names_follow_the_cost_map(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] gated: &str,
    #[case] expected: bool,
) {
    let names = supported(model, Some(provider), None).expect("a dispatch family has a list");
    assert_eq!(
        names.contains(&gated.to_owned()),
        expected,
        "{model}: {names:?}"
    );
}

// the plain OpenAIGPTConfig base adds no reasoning_effort, so Groq's own gate names it once
#[test]
fn groq_names_reasoning_effort_once() {
    let names = supported("openai/gpt-oss-120b", Some("groq"), None).expect("groq has a list");
    let efforts = names
        .iter()
        .filter(|name| name.as_str() == "reasoning_effort")
        .count();
    assert_eq!(efforts, 1);
}

#[rstest]
#[case::triton("my-ensemble", "triton", &["max_tokens", "max_completion_tokens"])]
#[case::nemotron_reward("nvidia/nemotron-4-340b-reward", "nvidia_nim", &["stream"])]
fn a_fixed_list_comes_back_whole(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] expected: &[&str],
) {
    let names = supported(model, Some(provider), None).expect("a dispatch family has a list");
    assert_eq!(names, expected);
}
