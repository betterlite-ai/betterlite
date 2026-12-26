#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

use super::{ProjectRef, Settings};
use crate::loader::{ConfigError, ConfigLoader};

const GITLAB: &str = "litellm_settings:\n  global_gitlab_config:\n    project: group/sub/repo\n    access_token: os.environ/GITLAB_TOKEN\n    auth_method: oauth\n    branch: develop\n    tag: v1.2.3\n    base_url: https://gitlab.example/api/v4\n    prompts_path: prompts/chat\n    folder: legacy\n";
const BITBUCKET: &str = "litellm_settings:\n  global_bitbucket_config:\n    workspace: team\n    repository: prompts\n    access_token: bb-token\n    branch: release\n    \"\": https://bitbucket.example/2.0\n    auth_method: basic\n    username: os.environ/BITBUCKET_USER\n";

fn load(yaml: &str) -> Result<Settings, ConfigError> {
    let lookup = BTreeMap::from([
        ("GITLAB_TOKEN".to_owned(), "glpat-env".to_owned()),
        ("BITBUCKET_USER".to_owned(), "builder".to_owned()),
    ]);
    ConfigLoader { lookup }
        .load(yaml)
        .map(|config| config.sections.prompt_repositories)
}

fn exposed(secret: Option<&SecretString>) -> Option<&str> {
    secret.map(ExposeSecret::expose_secret)
}

#[rstest]
#[case::absent("{}")]
#[case::empty_settings("litellm_settings: {}")]
#[case::both_null("litellm_settings: {global_gitlab_config: null, global_bitbucket_config: null}")]
fn missing_repositories_stay_none(#[case] yaml: &str) {
    let settings = load(yaml).unwrap();
    assert!(settings.gitlab.is_none());
    assert!(settings.bitbucket.is_none());
}

#[test]
fn gitlab_keys_load_with_the_token_from_the_environment() {
    let gitlab = load(GITLAB).unwrap().gitlab.unwrap();
    assert_eq!(
        gitlab.project,
        Some(ProjectRef::Path("group/sub/repo".to_owned()))
    );
    assert_eq!(exposed(gitlab.access_token.as_ref()), Some("glpat-env"));
    assert_eq!(gitlab.auth_method.as_deref(), Some("oauth"));
    assert_eq!(gitlab.branch.as_deref(), Some("develop"));
    assert_eq!(gitlab.tag.as_deref(), Some("v1.2.3"));
    assert_eq!(
        gitlab.base_url.as_deref(),
        Some("https://gitlab.example/api/v4")
    );
    assert_eq!(gitlab.prompts_path.as_deref(), Some("prompts/chat"));
    assert_eq!(gitlab.folder.as_deref(), Some("legacy"));
}

#[rstest]
#[case::number("12345", ProjectRef::Number(12_345))]
#[case::path("group/repo", ProjectRef::Path("group/repo".to_owned()))]
fn gitlab_project_keeps_its_yaml_type(#[case] project: &str, #[case] expected: ProjectRef) {
    let yaml = format!("litellm_settings:\n  global_gitlab_config:\n    project: {project}\n");
    let gitlab = load(&yaml).unwrap().gitlab.unwrap();
    assert_eq!(gitlab.project, Some(expected));
    assert!(gitlab.access_token.is_none());
    assert!(gitlab.branch.is_none());
}

#[test]
fn an_empty_gitlab_mapping_is_still_configured() {
    let gitlab = load("litellm_settings:\n  global_gitlab_config: {}\n")
        .unwrap()
        .gitlab
        .unwrap();
    assert!(gitlab.project.is_none());
    assert!(gitlab.access_token.is_none());
}

#[test]
fn bitbucket_keys_load_with_the_api_base_under_the_empty_key() {
    let bitbucket = load(BITBUCKET).unwrap().bitbucket.unwrap();
    assert_eq!(bitbucket.workspace.as_deref(), Some("team"));
    assert_eq!(bitbucket.repository.as_deref(), Some("prompts"));
    assert_eq!(exposed(bitbucket.access_token.as_ref()), Some("bb-token"));
    assert_eq!(bitbucket.branch.as_deref(), Some("release"));
    assert_eq!(
        bitbucket.base_url.as_deref(),
        Some("https://bitbucket.example/2.0")
    );
    assert_eq!(bitbucket.auth_method.as_deref(), Some("basic"));
    assert_eq!(bitbucket.username.as_deref(), Some("builder"));
}

#[rstest]
#[case::gitlab_token(
    "litellm_settings:\n  global_gitlab_config:\n    access_token: os.environ/MISSING_TOKEN\n",
    "litellm_settings.global_gitlab_config.access_token"
)]
#[case::gitlab_project(
    "litellm_settings:\n  global_gitlab_config:\n    project: os.environ/MISSING_TOKEN\n",
    "litellm_settings.global_gitlab_config.project"
)]
#[case::bitbucket_token(
    "litellm_settings:\n  global_bitbucket_config:\n    access_token: os.environ/MISSING_TOKEN\n",
    "litellm_settings.global_bitbucket_config.access_token"
)]
#[case::bitbucket_workspace(
    "litellm_settings:\n  global_bitbucket_config:\n    workspace: os.environ/MISSING_TOKEN\n",
    "litellm_settings.global_bitbucket_config.workspace"
)]
fn a_missing_environment_variable_names_the_key(#[case] yaml: &str, #[case] expected: &str) {
    let Err(ConfigError::MissingEnvironment { variable, path }) = load(yaml) else {
        panic!("the reference names an unset variable");
    };
    assert_eq!(variable, "MISSING_TOKEN");
    assert_eq!(path, expected);
}

#[rstest]
#[case::gitlab_list("litellm_settings:\n  global_gitlab_config: [project]\n")]
#[case::bitbucket_text("litellm_settings:\n  global_bitbucket_config: workspace\n")]
#[case::gitlab_branch_list("litellm_settings:\n  global_gitlab_config:\n    branch: [main]\n")]
fn a_value_of_the_wrong_type_fails_the_load(#[case] yaml: &str) {
    let _error = load(yaml).expect_err("a repository config of the wrong type fails the load");
}

// LiteLLM never reads base_url from this mapping, so betterlite refuses it instead of dropping it
#[test]
fn the_documented_bitbucket_base_url_key_is_unsupported() {
    let yaml = "litellm_settings:\n  global_bitbucket_config:\n    workspace: team\n    base_url: https://bitbucket.example/2.0\n";
    let Err(ConfigError::Unsupported { paths }) = load(yaml) else {
        panic!("base_url is not a key LiteLLM reads");
    };
    // serde_ignored marks the Option wrapper in a path with a question mark
    assert_eq!(
        paths,
        ["litellm_settings.global_bitbucket_config.?.base_url"]
    );
}
