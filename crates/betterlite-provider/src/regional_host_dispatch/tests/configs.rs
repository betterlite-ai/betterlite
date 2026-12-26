use std::collections::BTreeMap;

use crate::api::rerank_contracts::BaseRerankConfig as _;
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::dashscope_family::DashscopeFamily;
use betterlite_openai::dashscope_image::error::DashscopeImageError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::sync::Arc;

use crate::regional_host_dispatch::configs::{
    ImageSecretAnswers, RegionalImageConfig, RegionalImageKind, image_kind, rerank_config,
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

// B8171's config reads the brand's own rerank base and key, and keeps the brand's default URL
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
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(
        [
            ("DASHSCOPE_API_KEY", "sk-dashscope"),
            ("QWENCLOUD_API_KEY", "sk-qwencloud"),
            ("QWEN_AI_PLATFORM_API_KEY", "sk-qwen-platform"),
            ("DASHSCOPE_API_BASE_RERANK", "https://dash-rerank.example"),
            (
                "QWENCLOUD_API_BASE_RERANK",
                "https://qwencloud-rerank.example",
            ),
            (
                "QWEN_AI_PLATFORM_API_BASE_RERANK",
                "https://qwen-platform-rerank.example",
            ),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let secrets = live_with_reader(reader, None, Arc::default());
    let config = rerank_config(provider, None, None, &secrets)
        .await
        .unwrap()
        .unwrap();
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

#[tokio::test]
async fn other_rerank_providers_build_no_config() {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    assert!(
        rerank_config(ProviderId::Cohere, None, None, &secrets)
            .await
            .unwrap()
            .is_none()
    );
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::default_url(
    None,
    "https://dashscope-intl.aliyuncs.com/compatible-api/v1/reranks",
    true
)]
#[case::chat(
    Some("https://custom.aliyuncs.com/compatible-mode/v1/"),
    "https://custom.aliyuncs.com/compatible-api/v1/reranks",
    true
)]
#[case::other_host(
    Some("https://other.example/compatible-mode/v1"),
    "https://other.example/compatible-mode/v1/reranks",
    false
)]
#[case::empty(Some(""), "/reranks", false)]
#[tokio::test]
async fn base_after_call_key(
    #[case] base: Option<&str>,
    #[case] expected: &str,
    #[case] reads_base: bool,
) {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = rerank_config(
        ProviderId::Qwencloud,
        Some(&secret("given")),
        base,
        &secrets,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(config.get_complete_url(base, "", None), expected);
    let names = reader.reads.lock().unwrap();
    if reads_base {
        assert_eq!(names.as_slice(), ["QWENCLOUD_API_BASE_RERANK"]);
    } else {
        assert!(names.is_empty());
    }
}
