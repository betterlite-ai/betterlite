#![cfg(test)]

use reqwest::Client;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{SLOTS, args, environment};
use super::{Options, PromptSecurity, SetupError};
use crate::guardrail_registry::classes::ClassBuildError;
use crate::prompt_security_files::error::FileSanitizationError;

#[rstest]
#[case::key("PROMPT_SECURITY_API_KEY", None)]
#[case::base("PROMPT_SECURITY_API_BASE", None)]
#[case::empty_key("PROMPT_SECURITY_API_KEY", Some(""))]
#[case::empty_base("PROMPT_SECURITY_API_BASE", Some(""))]
fn missing_is_fatal(#[case] name: &str, #[case] value: Option<&str>) {
    let mut env = environment();
    env.remove(name);
    if let Some(text) = value {
        env.insert(name.to_owned(), text.to_owned());
    }
    let Err(error) =
        PromptSecurity::new(&args(), Options::default(), &env, Client::default(), SLOTS)
    else {
        panic!("missing secret accepted");
    };
    assert!(matches!(
        error,
        SetupError::Files(FileSanitizationError::MissingSecrets)
    ));
    let failure = ClassBuildError::from(error);
    assert!(!failure.skips_startup());
    assert!(!failure.to_string().contains("sample-key"));
}

#[test]
fn env_and_overrides() {
    let mut env = environment();
    env.insert("PROMPT_SECURITY_USER".to_owned(), "environment".to_owned());
    env.insert(
        "PROMPT_SECURITY_SYSTEM_PROMPT".to_owned(),
        "env prompt".to_owned(),
    );
    let mut config = args();
    let from_env =
        PromptSecurity::new(&config, Options::default(), &env, Client::default(), SLOTS).unwrap();
    assert_eq!(
        from_env.files.settings.api_key.expose_secret(),
        "sample-key"
    );
    assert_eq!(from_env.files.settings.api_base, "https://guard.example");
    assert_eq!(from_env.user.as_deref(), Some("environment"));
    assert_eq!(from_env.system_prompt.as_deref(), Some("env prompt"));
    config.api_base = Some("https://override.example".to_owned());
    config.api_key = Some(SecretString::from("override-key"));
    let options = Options {
        user: Some("user".to_owned()),
        system_prompt: Some(String::new()),
        check_tool_results: None,
        file_sanitization_timeout: None,
    };
    let explicit = PromptSecurity::new(&config, options, &env, Client::default(), SLOTS).unwrap();
    assert_eq!(
        explicit.files.settings.api_key.expose_secret(),
        "override-key"
    );
    assert_eq!(explicit.files.settings.api_base, "https://override.example");
    assert_eq!(explicit.user.as_deref(), Some("user"));
    assert_eq!(explicit.system_prompt.as_deref(), Some(""));
}

#[test]
fn empty_optional_env_is_unset() {
    let mut env = environment();
    env.insert("PROMPT_SECURITY_USER".to_owned(), String::new());
    env.insert("PROMPT_SECURITY_SYSTEM_PROMPT".to_owned(), String::new());
    let guard =
        PromptSecurity::new(&args(), Options::default(), &env, Client::default(), SLOTS).unwrap();
    assert_eq!(guard.user, None);
    assert_eq!(guard.system_prompt, None);
}
