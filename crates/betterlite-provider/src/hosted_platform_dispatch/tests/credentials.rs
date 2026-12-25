use std::sync::Arc;

use betterlite_config::sections::hosted_platform_keys::Settings;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::hosted_platform_dispatch::credentials::resolve;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::provider::credentials::{Passed, Purpose, Resolved};
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, manager};

const ACCOUNT_URL: &str =
    "https://api.cloudflare.com/client/v4/accounts/account-1234/ai/v1/chat/completions";

// what one resolve answered, and the names the manager was asked for in order
struct Outcome {
    api_key: Option<String>,
    api_base: Option<String>,
    asked: Vec<String>,
}

// one chain over a manager that answers the given provider variables, with the call's key and base and litellm's settings
async fn chain(
    platform: HostedPlatform,
    purpose: Purpose,
    passed: (Option<&str>, Option<&str>),
    keys: &Settings,
    answers: &[(&str, &str)],
) -> Outcome {
    let reader = manager(answers);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let passed_key = passed.0.map(SecretString::from);
    let call = Passed {
        api_key: passed_key.as_ref(),
        api_base: passed.1,
    };
    let Resolved { api_key, api_base } = resolve(platform, purpose, call, keys, &secrets)
        .await
        .expect("the chain resolves");
    Outcome {
        api_key: api_key.map(|key| key.expose_secret().to_owned()),
        api_base,
        asked: asked(&reader),
    }
}

fn litellm(
    api_base: Option<&str>,
    api_key: Option<&str>,
    groq_key: Option<&str>,
    cloudflare_api_key: Option<&str>,
) -> Settings {
    Settings {
        api_base: api_base.map(str::to_owned),
        api_key: api_key.map(SecretString::from),
        headers: None,
        groq_key: groq_key.map(SecretString::from),
        cloudflare_api_key: cloudflare_api_key.map(SecretString::from),
    }
}

// _complete_groq's base chain: the passed base, litellm.api_base, GROQ_API_BASE, then the public default
#[rstest]
#[case::passed_base(Some("http://passed.example/v1"), Some("http://global.example/v1"), "http://passed.example/v1", &[])]
#[case::global_base(None, Some("http://global.example/v1"), "http://global.example/v1", &[])]
#[case::empty_passed_base(Some(""), Some("http://global.example/v1"), "http://global.example/v1", &[])]
#[case::environment_base(None, None, "http://env.example/v1", &["GROQ_API_BASE"])]
#[tokio::test]
async fn groq_resolves_the_base_chain_in_order(
    #[case] passed: Option<&str>,
    #[case] global: Option<&str>,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let keys = litellm(global, None, None, None);
    let answers = [("GROQ_API_BASE", "http://env.example/v1")];
    let outcome = chain(
        HostedPlatform::Groq,
        Purpose::Chat,
        (Some("sk-passed"), passed),
        &keys,
        &answers,
    )
    .await;
    assert_eq!(outcome.api_base.as_deref(), Some(expected));
    assert_eq!(outcome.asked, names);
}

#[tokio::test]
async fn groq_falls_back_to_the_public_base() {
    let keys = litellm(None, None, None, None);
    let outcome = chain(
        HostedPlatform::Groq,
        Purpose::Chat,
        (Some("sk-passed"), None),
        &keys,
        &[],
    )
    .await;
    assert_eq!(
        outcome.api_base.as_deref(),
        Some("https://api.groq.com/openai/v1")
    );
    assert_eq!(outcome.asked, ["GROQ_API_BASE"]);
}

// _complete_groq's key chain: the passed key, litellm.api_key, litellm.groq_key, then GROQ_API_KEY
#[rstest]
#[case::passed_key(Some("sk-passed"), Some("sk-global"), Some("sk-groq"), Some("sk-passed"), &[])]
#[case::global_key(None, Some("sk-global"), Some("sk-groq"), Some("sk-global"), &[])]
#[case::empty_passed_key(Some(""), Some("sk-global"), None, Some("sk-global"), &[])]
#[case::groq_key(None, None, Some("sk-groq"), Some("sk-groq"), &[])]
#[case::environment_key(None, None, None, Some("sk-env"), &["GROQ_API_KEY"])]
#[tokio::test]
async fn groq_resolves_the_key_chain_in_order(
    #[case] passed: Option<&str>,
    #[case] global: Option<&str>,
    #[case] groq: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let keys = litellm(None, global, groq, None);
    let answers = [("GROQ_API_KEY", "sk-env")];
    let outcome = chain(
        HostedPlatform::Groq,
        Purpose::Chat,
        (passed, Some("http://passed.example/v1")),
        &keys,
        &answers,
    )
    .await;
    assert_eq!(outcome.api_key.as_deref(), expected);
    assert_eq!(outcome.asked, names);
}

// _complete_cloudflare's key chain: the passed key, litellm.cloudflare_api_key, litellm.api_key, then CLOUDFLARE_API_KEY
#[rstest]
#[case::passed_key(Some("sk-passed"), (Some("sk-cloudflare"), Some("sk-global")), &[], Some("sk-passed"), &[])]
#[case::cloudflare_key(None, (Some("sk-cloudflare"), Some("sk-global")), &[], Some("sk-cloudflare"), &[])]
#[case::global_key(None, (None, Some("sk-global")), &[], Some("sk-global"), &[])]
#[case::environment_key(None, (None, None), &[("CLOUDFLARE_API_KEY", "sk-env")], Some("sk-env"), &["CLOUDFLARE_API_KEY"])]
#[case::no_key(None, (None, None), &[], None, &["CLOUDFLARE_API_KEY"])]
#[tokio::test]
async fn cloudflare_resolves_the_key_chain_in_order(
    #[case] passed: Option<&str>,
    #[case] settings_keys: (Option<&str>, Option<&str>),
    #[case] answers: &[(&str, &str)],
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let (cloudflare, global) = settings_keys;
    let keys = litellm(None, global, None, cloudflare);
    let outcome = chain(
        HostedPlatform::Cloudflare,
        Purpose::Chat,
        (passed, Some("https://passed.example.com/v1")),
        &keys,
        answers,
    )
    .await;
    assert_eq!(outcome.api_key.as_deref(), expected);
    assert_eq!(outcome.asked, names);
}

// _complete_cloudflare's base chain: the passed base, litellm.api_base, CLOUDFLARE_API_BASE, then the account URL its config builds
#[rstest]
#[case::passed_base(Some("https://passed.example.com/v1"), Some("https://global.example.com/v1"), Some("https://passed.example.com/v1"), &[])]
#[case::global_base(None, Some("https://global.example.com/v1"), Some("https://global.example.com/v1"), &[])]
#[case::environment_base(None, None, Some("https://env.example.com/v1"), &["CLOUDFLARE_API_BASE"])]
#[tokio::test]
async fn cloudflare_resolves_the_base_chain_in_order(
    #[case] passed: Option<&str>,
    #[case] global: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let keys = litellm(global, None, None, None);
    let answers = [
        ("CLOUDFLARE_API_BASE", "https://env.example.com/v1"),
        ("CLOUDFLARE_ACCOUNT_ID", "account-1234"),
    ];
    let outcome = chain(
        HostedPlatform::Cloudflare,
        Purpose::Chat,
        (Some("sk-passed"), passed),
        &keys,
        &answers,
    )
    .await;
    assert_eq!(outcome.api_base.as_deref(), expected);
    assert_eq!(outcome.asked, names);
}

// a missing account id leaves the base unset, so the arm's complete_url raises MissingAccountId
#[rstest]
#[case::account_id(&[("CLOUDFLARE_ACCOUNT_ID", "account-1234")], Some(ACCOUNT_URL))]
#[case::no_account_id(&[], None)]
#[tokio::test]
async fn cloudflare_builds_the_account_url_only_from_an_account_id(
    #[case] answers: &[(&str, &str)],
    #[case] expected: Option<&str>,
) {
    let keys = litellm(None, None, None, None);
    let outcome = chain(
        HostedPlatform::Cloudflare,
        Purpose::Chat,
        (Some("sk-passed"), None),
        &keys,
        answers,
    )
    .await;
    assert_eq!(outcome.api_base.as_deref(), expected);
    assert_eq!(
        outcome.asked,
        ["CLOUDFLARE_API_BASE", "CLOUDFLARE_ACCOUNT_ID"]
    );
}

// main.py's fireworks_ai embedding arm: the passed key, litellm.api_key, then FIREWORKS_AI_API_KEY, with the base left as it came
#[rstest]
#[case::passed_key(Some("sk-passed"), Some("sk-global"), Some("sk-passed"), &[])]
#[case::global_key(None, Some("sk-global"), Some("sk-global"), &[])]
#[case::environment_key(None, None, Some("sk-env"), &["FIREWORKS_AI_API_KEY"])]
#[tokio::test]
async fn fireworks_embedding_resolves_its_key_chain_in_order(
    #[case] passed: Option<&str>,
    #[case] global: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let keys = litellm(None, global, None, None);
    let answers = [("FIREWORKS_AI_API_KEY", "sk-env")];
    let outcome = chain(
        HostedPlatform::FireworksAi,
        Purpose::Embedding,
        (passed, None),
        &keys,
        &answers,
    )
    .await;
    assert_eq!(outcome.api_key.as_deref(), expected);
    assert_eq!(outcome.api_base, None);
    assert_eq!(outcome.asked, names);
}

// every other platform and purpose already has its names from get_llm_provider, so the stage reads nothing
#[rstest]
#[case::fireworks_chat(HostedPlatform::FireworksAi, Purpose::Chat)]
#[case::groq_embedding(HostedPlatform::Groq, Purpose::Embedding)]
#[case::cloudflare_embedding(HostedPlatform::Cloudflare, Purpose::Embedding)]
#[case::together_chat(HostedPlatform::TogetherAi, Purpose::Chat)]
#[case::perplexity_chat(HostedPlatform::Perplexity, Purpose::Chat)]
#[case::nvidia_nim_embedding(HostedPlatform::NvidiaNim, Purpose::Embedding)]
#[tokio::test]
async fn other_platforms_and_purposes_read_nothing(
    #[case] platform: HostedPlatform,
    #[case] purpose: Purpose,
) {
    let keys = litellm(None, None, None, None);
    let answers = [
        ("GROQ_API_KEY", "sk-env"),
        ("FIREWORKS_AI_API_KEY", "sk-env"),
    ];
    let outcome = chain(platform, purpose, (None, None), &keys, &answers).await;
    assert_eq!(outcome.api_key, None);
    assert_eq!(outcome.api_base, None);
    assert!(outcome.asked.is_empty());
}
