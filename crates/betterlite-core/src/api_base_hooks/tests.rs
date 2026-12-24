#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_config::sections::Section as _;
use betterlite_config::sections::copilot_chat::{Raw, Settings};
use betterlite_models::api_base_lookup::{ApiBaseError, ApiBaseHooks as _, LoginFreeProvider};
use betterlite_openai::chatgpt::chat::Authenticator;
use betterlite_openai::chatgpt::login::error::LoginError;
use rstest::rstest;
use secrecy::SecretString;

use super::{ProviderApiBaseHooks, VertexClaudeTarget};

const CHATGPT_BASE: &str = "https://chatgpt.com/backend-api/codex";
const COPILOT_VARIABLE: &str = "GITHUB_COPILOT_API_BASE";
const BUILDER_REFUSAL: &str = "the url builder refused the target";

struct FixedLogin;

impl Authenticator for FixedLogin {
    fn api_base(&self) -> &str {
        CHATGPT_BASE
    }

    fn access_token(&mut self) -> impl Future<Output = Result<SecretString, LoginError>> + Send {
        ready(Ok(SecretString::from(String::from("never-read"))))
    }

    fn account_id(&mut self) -> Option<String> {
        None
    }
}

// every target field in order, so a test sees what the hook handed B1304's builder; an empty project is its refusal
fn spelled_url(target: &VertexClaudeTarget<'_>) -> Result<String, ApiBaseError> {
    if target.project.is_empty() {
        return Err(ApiBaseError::InvalidVertexLocation {
            message: BUILDER_REFUSAL.to_owned(),
        });
    }
    Ok(format!(
        "{}|{}|{}|{}",
        target.location, target.project, target.model, target.stream
    ))
}

fn copilot_settings(variable: Option<&str>) -> Settings {
    let environment: BTreeMap<String, String> = variable
        .map(|value| (COPILOT_VARIABLE.to_owned(), value.to_owned()))
        .into_iter()
        .collect();
    Raw::default().convert(&environment).unwrap()
}

fn hooks(endpoint: Option<&str>, variable: Option<&str>) -> ProviderApiBaseHooks<FixedLogin> {
    ProviderApiBaseHooks {
        copilot_endpoint: endpoint.map(str::to_owned),
        copilot: copilot_settings(variable),
        chatgpt: FixedLogin,
        vertex_url: spelled_url,
    }
}

#[rstest]
#[case::cached_endpoint_first(
    Some("https://api.individual.githubcopilot.com"),
    Some("https://copilot.env.example"),
    "https://api.individual.githubcopilot.com"
)]
#[case::empty_cache_reads_the_variable(
    Some(""),
    Some("https://copilot.env.example"),
    "https://copilot.env.example"
)]
#[case::no_cache_reads_the_variable(
    None,
    Some("https://copilot.env.example"),
    "https://copilot.env.example"
)]
#[case::empty_variable_is_unset(None, Some(""), "https://api.githubcopilot.com")]
#[case::nothing_set_is_the_public_api(None, None, "https://api.githubcopilot.com")]
fn copilot_base_follows_the_login_free_order(
    #[case] endpoint: Option<&str>,
    #[case] variable: Option<&str>,
    #[case] expected: &str,
) {
    let answer = hooks(endpoint, variable).login_free_api_base(LoginFreeProvider::GithubCopilot);

    assert_eq!(answer.as_deref(), Some(expected));
}

#[test]
fn chatgpt_base_is_the_login_base() {
    let answer = hooks(Some("https://api.individual.githubcopilot.com"), None)
        .login_free_api_base(LoginFreeProvider::Chatgpt);

    assert_eq!(answer.as_deref(), Some(CHATGPT_BASE));
}

#[rstest]
#[case::streaming(true, "us-east5|project-1|claude-sonnet-4|true")]
#[case::buffered(false, "us-east5|project-1|claude-sonnet-4|false")]
fn vertex_url_hands_the_stream_flag_to_the_builder(#[case] stream: bool, #[case] expected: &str) {
    let url = hooks(None, None)
        .vertex_claude_url("us-east5", "project-1", "claude-sonnet-4", stream)
        .unwrap();

    assert_eq!(url, expected);
}

#[rstest]
#[case::host_injection("evil.example/x")]
#[case::uppercase("US-EAST5")]
#[case::empty("")]
fn vertex_url_refuses_a_bad_location_before_building(#[case] location: &str) {
    let error = hooks(None, None)
        .vertex_claude_url(location, "project-1", "claude-sonnet-4", false)
        .unwrap_err();

    assert_eq!(
        error,
        ApiBaseError::InvalidVertexLocation {
            message: "invalid vertex_location format".to_owned(),
        }
    );
}

#[test]
fn vertex_url_passes_the_builder_refusal_through() {
    let error = hooks(None, None)
        .vertex_claude_url("us-east5", "", "claude-sonnet-4", false)
        .unwrap_err();

    assert_eq!(
        error,
        ApiBaseError::InvalidVertexLocation {
            message: BUILDER_REFUSAL.to_owned(),
        }
    );
}
