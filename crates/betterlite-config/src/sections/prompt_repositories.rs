use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::{resolve_secret, resolve_string};
use crate::sections::Section;

const GITLAB_PATH: &str = "litellm_settings.global_gitlab_config";
const BITBUCKET_PATH: &str = "litellm_settings.global_bitbucket_config";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    global_gitlab_config: Option<RawGitLab>,
    global_bitbucket_config: Option<RawBitBucket>,
}

#[derive(Debug, Deserialize)]
struct RawGitLab {
    project: Option<RawProject>,
    access_token: Option<SecretString>,
    auth_method: Option<String>,
    branch: Option<String>,
    tag: Option<String>,
    base_url: Option<String>,
    prompts_path: Option<String>,
    folder: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawProject {
    Number(i64),
    Path(String),
}

#[derive(Debug, Deserialize)]
struct RawBitBucket {
    workspace: Option<String>,
    repository: Option<String>,
    access_token: Option<SecretString>,
    branch: Option<String>,
    // LiteLLM's BitBucketClient reads the API base from the key "", not from the documented base_url
    #[serde(rename = "")]
    base_url: Option<String>,
    auth_method: Option<String>,
    username: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectRef {
    Number(i64),
    Path(String),
}

// litellm.global_gitlab_config: the keys GitLabClient reads, each left to the client's default when absent
#[derive(Debug, Clone)]
pub struct GitLabRepository {
    pub project: Option<ProjectRef>,
    pub access_token: Option<SecretString>,
    pub auth_method: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub base_url: Option<String>,
    pub prompts_path: Option<String>,
    pub folder: Option<String>,
}

// litellm.global_bitbucket_config: the keys BitBucketClient reads
#[derive(Debug, Clone)]
pub struct BitBucketRepository {
    pub workspace: Option<String>,
    pub repository: Option<String>,
    pub access_token: Option<SecretString>,
    pub branch: Option<String>,
    pub base_url: Option<String>,
    pub auth_method: Option<String>,
    pub username: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub gitlab: Option<GitLabRepository>,
    pub bitbucket: Option<BitBucketRepository>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let settings = self.litellm_settings;
        let gitlab = settings
            .global_gitlab_config
            .map(|raw| raw.resolve(lookup))
            .transpose()?;
        let bitbucket = settings
            .global_bitbucket_config
            .map(|raw| raw.resolve(lookup))
            .transpose()?;
        Ok(Settings { gitlab, bitbucket })
    }
}

impl RawGitLab {
    fn resolve(self, lookup: &dyn EnvironmentLookup) -> Result<GitLabRepository, ConfigError> {
        let project = match self.project {
            Some(RawProject::Number(number)) => Some(ProjectRef::Number(number)),
            Some(RawProject::Path(path)) => Some(ProjectRef::Path(resolve_string(
                path,
                &format!("{GITLAB_PATH}.project"),
                lookup,
            )?)),
            None => None,
        };
        Ok(GitLabRepository {
            project,
            access_token: resolve_secret(
                self.access_token,
                &format!("{GITLAB_PATH}.access_token"),
                lookup,
            )?,
            auth_method: text(self.auth_method, GITLAB_PATH, "auth_method", lookup)?,
            branch: text(self.branch, GITLAB_PATH, "branch", lookup)?,
            tag: text(self.tag, GITLAB_PATH, "tag", lookup)?,
            base_url: text(self.base_url, GITLAB_PATH, "base_url", lookup)?,
            prompts_path: text(self.prompts_path, GITLAB_PATH, "prompts_path", lookup)?,
            folder: text(self.folder, GITLAB_PATH, "folder", lookup)?,
        })
    }
}

impl RawBitBucket {
    fn resolve(self, lookup: &dyn EnvironmentLookup) -> Result<BitBucketRepository, ConfigError> {
        Ok(BitBucketRepository {
            workspace: text(self.workspace, BITBUCKET_PATH, "workspace", lookup)?,
            repository: text(self.repository, BITBUCKET_PATH, "repository", lookup)?,
            access_token: resolve_secret(
                self.access_token,
                &format!("{BITBUCKET_PATH}.access_token"),
                lookup,
            )?,
            branch: text(self.branch, BITBUCKET_PATH, "branch", lookup)?,
            base_url: text(self.base_url, BITBUCKET_PATH, "", lookup)?,
            auth_method: text(self.auth_method, BITBUCKET_PATH, "auth_method", lookup)?,
            username: text(self.username, BITBUCKET_PATH, "username", lookup)?,
        })
    }
}

// the proxy resolves os.environ/ references across the whole config before these keys reach litellm
fn text(
    value: Option<String>,
    section: &str,
    key: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<Option<String>, ConfigError> {
    value
        .map(|raw| resolve_string(raw, &format!("{section}.{key}"), lookup))
        .transpose()
}

mod tests;
