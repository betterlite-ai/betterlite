use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::regional_host_keys::{Environment, Settings};
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_context::resource_config_selection::responses::ResponsesConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::dashscope_family::DashscopeFamily;
use betterlite_openai::dashscope_image::error::DashscopeImageError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::regional_host_dispatch::configs::{
    ImageSecretAnswers, RegionalImageConfig, RegionalImageKind, image_kind, rerank_config,
    responses_config,
};

use super::support::secret;

// B8172's three brands and B8174's ModelScope each read their own names at the call, a brand key before DashScope's
#[rstest]
#[case::dashscope(
    ImageGenerationConfigTag::DashscopeFamily(String::from("dashscope")),
    RegionalImageKind::Family(DashscopeFamily::Dashscope),
    &["DASHSCOPE_API_KEY"][..],
    "DASHSCOPE_API_BASE_IMAGE"
)]
#[case::qwencloud(
    ImageGenerationConfigTag::DashscopeFamily(String::from("qwencloud")),
    RegionalImageKind::Family(DashscopeFamily::QwenCloud),
    &["QWENCLOUD_API_KEY", "DASHSCOPE_API_KEY"][..],
    "QWENCLOUD_API_BASE_IMAGE"
)]
#[case::qwen_ai_platform(
    ImageGenerationConfigTag::DashscopeFamily(String::from("qwen_ai_platform")),
    RegionalImageKind::Family(DashscopeFamily::QwenAiPlatform),
    &["QWEN_AI_PLATFORM_API_KEY", "DASHSCOPE_API_KEY"][..],
    "QWEN_AI_PLATFORM_API_BASE_IMAGE"
)]
#[case::modelscope(
    ImageGenerationConfigTag::ModelScope(String::from("Qwen/Qwen-Image")),
    RegionalImageKind::ModelScope,
    &["MODELSCOPE_API_KEY"][..],
    "MODELSCOPE_API_BASE"
)]
fn image_tags_name_the_secrets_their_config_reads(
    #[case] tag: ImageGenerationConfigTag,
    #[case] kind: RegionalImageKind,
    #[case] keys: &[&str],
    #[case] base: &str,
) {
    assert_eq!(image_kind(&tag), Some(kind));
    let names = kind.secret_names();
    assert_eq!(names.keys, keys);
    assert_eq!(names.base, base);
}

// the answers the call read become the brand config's key and image base
#[rstest]
#[case::dashscope(DashscopeFamily::Dashscope)]
#[case::qwencloud(DashscopeFamily::QwenCloud)]
#[case::qwen_ai_platform(DashscopeFamily::QwenAiPlatform)]
fn family_image_config_takes_the_answers(#[case] brand: DashscopeFamily) {
    let answers = ImageSecretAnswers {
        key: Some(secret("sk-answered")),
        base: Some(String::from("https://image.example")),
    };
    let RegionalImageConfig::DashscopeFamily(config) =
        RegionalImageKind::Family(brand).config(answers)
    else {
        panic!("a family kind builds B8172's config");
    };
    assert_eq!(config.complete_url(None), "https://image.example");
    let headers = config
        .validate_environment(None, &BTreeMap::new())
        .expect("the answered key resolves");
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-answered")
    );
}

// with nothing answered a brand keeps its own default base and its own missing key message
#[rstest]
#[case::dashscope(
    DashscopeFamily::Dashscope,
    "https://dashscope-intl.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation",
    "DASHSCOPE_API_KEY is not set"
)]
#[case::qwen_ai_platform(
    DashscopeFamily::QwenAiPlatform,
    "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation",
    "Qianwen AI Platform API key is required. Set 'QWEN_AI_PLATFORM_API_KEY' or 'DASHSCOPE_API_KEY' env var or pass api_key explicitly."
)]
fn unanswered_family_config_keeps_the_brand_defaults(
    #[case] brand: DashscopeFamily,
    #[case] default_base: &str,
    #[case] message: &str,
) {
    let RegionalImageConfig::DashscopeFamily(config) =
        RegionalImageKind::Family(brand).config(ImageSecretAnswers::default())
    else {
        panic!("a family kind builds B8172's config");
    };
    assert_eq!(config.complete_url(None), default_base);
    let failure = config
        .validate_environment(None, &BTreeMap::new())
        .expect_err("no key is set");
    assert_eq!(
        failure,
        DashscopeImageError::MissingKey {
            message: message.to_owned()
        }
    );
}

// B8174's ModelScope config carries the answered base and key its request functions take
#[test]
fn modelscope_image_config_takes_the_answers() {
    let answers = ImageSecretAnswers {
        key: Some(secret("sk-modelscope")),
        base: Some(String::from("https://modelscope.example/v1")),
    };
    let RegionalImageConfig::ModelScope(config) = RegionalImageKind::ModelScope.config(answers)
    else {
        panic!("the modelscope kind builds B8174's config");
    };
    assert_eq!(
        config.environment_base.as_deref(),
        Some("https://modelscope.example/v1")
    );
    assert_eq!(
        config
            .environment_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-modelscope"))
    );
}

#[rstest]
#[case::openai(ImageGenerationConfigTag::OpenAi(String::from("gpt-image-1")))]
#[case::edenai(ImageGenerationConfigTag::EdenAi)]
#[case::unknown_brand(ImageGenerationConfigTag::DashscopeFamily(String::from("openai")))]
fn other_image_tags_build_no_config(#[case] tag: ImageGenerationConfigTag) {
    assert_eq!(image_kind(&tag), None);
}

const FAMILY_NAMES: [&str; 6] = [
    "DASHSCOPE_API_KEY",
    "QWENCLOUD_API_KEY",
    "QWEN_AI_PLATFORM_API_KEY",
    "DASHSCOPE_API_BASE_RERANK",
    "QWENCLOUD_API_BASE_RERANK",
    "QWEN_AI_PLATFORM_API_BASE_RERANK",
];
const ANSWERS: [(&str, &str); 6] = [
    ("DASHSCOPE_API_BASE_RERANK", "https://dash-rerank.example"),
    (
        "QWENCLOUD_API_BASE_RERANK",
        "https://qwencloud-rerank.example",
    ),
    (
        "QWEN_AI_PLATFORM_API_BASE_RERANK",
        "https://qwen-platform-rerank.example",
    ),
    ("DASHSCOPE_API_KEY", "sk-dashscope"),
    ("QWENCLOUD_API_KEY", "sk-qwencloud"),
    ("QWEN_AI_PLATFORM_API_KEY", "sk-qwen-platform"),
];
const DASHSCOPE_CHAT: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";

// a manager that hosts every family name, answers the given ones and records each name it is asked for
fn answering(answers: &[(&str, &str)]) -> (Arc<RecordingReader>, LiveSecrets) {
    let recording = Arc::new(RecordingReader::default());
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    let hosted = FAMILY_NAMES.iter().map(|name| (*name).to_owned()).collect();
    let secrets = live_with_reader(Arc::clone(&recording), Some(hosted), Arc::default());
    (recording, secrets)
}

// B8171's config reads the brand's own rerank base and key at the call, and keeps the brand's default URL
#[rstest]
#[case::dashscope(
    ProviderId::Dashscope,
    "https://dash-rerank.example",
    "sk-dashscope",
    "https://dashscope.aliyuncs.com/compatible-api/v1/reranks"
)]
#[case::qwencloud(
    ProviderId::Qwencloud,
    "https://qwencloud-rerank.example",
    "sk-qwencloud",
    "https://dashscope-intl.aliyuncs.com/compatible-api/v1/reranks"
)]
#[case::qwen_ai_platform(
    ProviderId::QwenAiPlatform,
    "https://qwen-platform-rerank.example",
    "sk-qwen-platform",
    "https://dashscope.aliyuncs.com/compatible-api/v1/reranks"
)]
#[tokio::test]
async fn dashscope_rerank_selection_builds_the_rerank_config(
    #[case] provider: ProviderId,
    #[case] expected_env: &str,
    #[case] expected_key: &str,
    #[case] expected_default: &str,
) {
    let (_recording, secrets) = answering(&ANSWERS);
    let config = rerank_config(provider, None, None, &secrets)
        .await
        .expect("the names read")
        .expect("the brand has a rerank config");
    assert_eq!(config.rerank_env_value, expected_env);
    assert_eq!(config.default_rerank_url, expected_default);
    assert_eq!(
        config
            .identity
            .env_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from(expected_key))
    );
}

// a given key, a base that is not chat-shaped and a key nothing answers each stop the chain before a name
#[rstest]
#[case::dashscope_key_given(ProviderId::Dashscope, Some("sk-call"), Some(DASHSCOPE_CHAT), &ANSWERS, &["DASHSCOPE_API_BASE_RERANK"])]
#[case::dashscope_empty_key_kept(ProviderId::Dashscope, Some(""), None, &ANSWERS, &["DASHSCOPE_API_BASE_RERANK"])]
#[case::brand_empty_key_reads_on(ProviderId::Qwencloud, Some(""), Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1/"), &ANSWERS, &["QWENCLOUD_API_KEY", "QWENCLOUD_API_BASE_RERANK"])]
#[case::brand_key_unset_reads_dashscope(ProviderId::QwenAiPlatform, None, None, &[("DASHSCOPE_API_KEY", "sk-dashscope")], &["QWEN_AI_PLATFORM_API_KEY", "DASHSCOPE_API_KEY", "QWEN_AI_PLATFORM_API_BASE_RERANK"])]
#[case::missing_key_reads_no_base(ProviderId::QwenAiPlatform, None, None, &[], &["QWEN_AI_PLATFORM_API_KEY", "DASHSCOPE_API_KEY"])]
#[case::own_base_kept(ProviderId::QwenAiPlatform, Some("sk-call"), Some("https://rerank.example/v1"), &ANSWERS, &[])]
#[case::other_host_kept(ProviderId::Dashscope, Some("sk-call"), Some("https://example.com/compatible-mode/v1"), &ANSWERS, &[])]
#[tokio::test]
async fn reads_each_family_name_only_where_the_chain_reaches_it(
    #[case] provider: ProviderId,
    #[case] api_key: Option<&str>,
    #[case] api_base: Option<&str>,
    #[case] answers: &[(&str, &str)],
    #[case] expected: &[&str],
) {
    let (recording, secrets) = answering(answers);
    let key = api_key.map(SecretString::from);
    rerank_config(provider, key.as_ref(), api_base, &secrets)
        .await
        .expect("the names read")
        .expect("the brand has a rerank config");
    let reads = recording.reads.lock().unwrap().clone();
    assert_eq!(reads, expected);
}

#[tokio::test]
async fn other_rerank_providers_build_no_config() {
    let (recording, secrets) = answering(&ANSWERS);
    let config = rerank_config(ProviderId::Cohere, None, None, &secrets)
        .await
        .expect("no name is read");
    assert!(config.is_none());
    let reads = recording.reads.lock().unwrap().clone();
    assert!(reads.is_empty());
}

#[test]
fn volcengine_responses_selection_builds_the_config() {
    let settings = Settings::default();
    assert!(responses_config(&ResponsesConfigTag::VolcEngine, &settings).is_some());
    assert!(responses_config(&ResponsesConfigTag::OpenAi, &settings).is_none());
}

// B8176's chains put the request's key and base before litellm's global ones, and each before its environment variables
#[test]
fn volcengine_responses_config_uses_b8176_key_and_base_chains() {
    let settings = volcengine_settings();
    let config = responses_config(&ResponsesConfigTag::VolcEngine, &settings)
        .expect("the volcengine tag builds B8176's config");
    let request_key = secret("sk-request");
    let request_headers = config
        .validate_environment(&BTreeMap::new(), Some(&request_key))
        .expect("the request key resolves");
    assert_eq!(
        request_headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-request")
    );
    assert_eq!(
        config.complete_url(Some("https://request.example")),
        "https://request.example/api/v3/responses"
    );
    let global_headers = config
        .validate_environment(&BTreeMap::new(), None)
        .expect("the global key resolves");
    assert_eq!(
        global_headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-global")
    );
    assert_eq!(
        config.complete_url(None),
        "https://global.example/api/v3/responses"
    );
}

// the global key and base, with the ARK and Volcengine environment values B8176's chains read behind them
fn volcengine_settings() -> Settings {
    Settings {
        api_base: Some(String::from("https://global.example")),
        api_key: Some(secret("sk-global")),
        headers: None,
        gigachat_key: None,
        nlp_cloud_key: None,
        environment: Environment {
            ark_api_key: Some(secret("sk-ark")),
            ark_api_base: Some(String::from("https://ark.example")),
            dashscope_api_key: None,
            dashscope_base: None,
            dashscope_image_base: None,
            dashscope_rerank_base: None,
            minimax_api_base: None,
            minimax_api_key: None,
            modelscope_api_base: None,
            modelscope_api_key: None,
            nlp_cloud_api_base: None,
            nlp_cloud_api_key: None,
            qwen_ai_platform_base: None,
            qwen_ai_platform_image_base: None,
            qwen_ai_platform_key: None,
            qwen_ai_platform_rerank_base: None,
            qwencloud_base: None,
            qwencloud_image_base: None,
            qwencloud_key: None,
            qwencloud_rerank_base: None,
            tencent_api_base: None,
            tencent_api_key: None,
            volcengine_api_base: Some(String::from("https://volcengine.example")),
            volcengine_api_key: Some(secret("sk-volcengine")),
        },
    }
}

// with no request or global value the environment answers: ARK_API_KEY before VOLCENGINE_API_KEY, and VOLCENGINE_API_BASE before ARK_API_BASE
#[test]
fn volcengine_responses_config_falls_back_to_the_environment() {
    let mut settings = Settings::default();
    settings.environment.ark_api_key = Some(secret("sk-ark"));
    settings.environment.volcengine_api_key = Some(secret("sk-volcengine"));
    settings.environment.volcengine_api_base = Some(String::from("https://volcengine.example"));
    settings.environment.ark_api_base = Some(String::from("https://ark.example"));
    let config = responses_config(&ResponsesConfigTag::VolcEngine, &settings)
        .expect("the tag builds a config");
    let headers = config
        .validate_environment(&BTreeMap::new(), None)
        .expect("ARK_API_KEY resolves a key");
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-ark")
    );
    assert_eq!(
        config.complete_url(None),
        "https://volcengine.example/api/v3/responses"
    );
    let empty = Settings::default();
    let empty_config = responses_config(&ResponsesConfigTag::VolcEngine, &empty)
        .expect("the tag still builds a config");
    // the text is the VolcengineResponsesError message; LiteLLM's Responses text differs (docs/deviations/B8312.yaml)
    let error = empty_config
        .validate_environment(&BTreeMap::new(), None)
        .expect_err("the missing key is an error");
    assert_eq!(
        error.to_string(),
        "api_key is required for Volcengine authentication"
    );
}
