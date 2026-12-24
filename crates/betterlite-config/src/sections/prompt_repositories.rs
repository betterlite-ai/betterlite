use std::mem;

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
    global_gitlab_config: Option<GitLabRepository>,
    global_bitbucket_config: Option<BitBucketRepository>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ProjectRef {
    Number(i64),
    Path(String),
}

// litellm.global_gitlab_config: the keys GitLabClient reads, each left to the client's default when absent
#[derive(Debug, Clone, Deserialize)]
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
#[derive(Debug, Clone, Deserialize)]
pub struct BitBucketRepository {
    pub workspace: Option<String>,
    pub repository: Option<String>,
    pub access_token: Option<SecretString>,
    pub branch: Option<String>,
    // LiteLLM's BitBucketClient reads the API base from the key "", not from the documented base_url
    #[serde(rename = "")]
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
        let mut gitlab = settings.global_gitlab_config;
        if let Some(repository) = &mut gitlab {
            if let Some(ProjectRef::Path(path)) = &mut repository.project {
                *path = resolve_string(mem::take(path), &format!("{GITLAB_PATH}.project"), lookup)?;
            }
            let texts = [
                ("auth_method", &mut repository.auth_method),
                ("branch", &mut repository.branch),
                ("tag", &mut repository.tag),
                ("base_url", &mut repository.base_url),
                ("prompts_path", &mut repository.prompts_path),
                ("folder", &mut repository.folder),
            ];
            resolve_keys(GITLAB_PATH, &mut repository.access_token, texts, lookup)?;
        }
        let mut bitbucket = settings.global_bitbucket_config;
        if let Some(repository) = &mut bitbucket {
            let texts = [
                ("workspace", &mut repository.workspace),
                ("repository", &mut repository.repository),
                ("branch", &mut repository.branch),
                ("", &mut repository.base_url),
                ("auth_method", &mut repository.auth_method),
                ("username", &mut repository.username),
            ];
            resolve_keys(BITBUCKET_PATH, &mut repository.access_token, texts, lookup)?;
        }
        Ok(Settings { gitlab, bitbucket })
    }
}

// the proxy resolves os.environ/ references across the whole config before these keys reach litellm
fn resolve_keys<const KEYS: usize>(
    section: &str,
    access_token: &mut Option<SecretString>,
    texts: [(&str, &mut Option<String>); KEYS],
    lookup: &dyn EnvironmentLookup,
) -> Result<(), ConfigError> {
    let token_path = format!("{section}.access_token");
    *access_token = resolve_secret(access_token.take(), &token_path, lookup)?;
    for (key, text) in texts {
        if let Some(value) = text {
            *value = resolve_string(mem::take(value), &format!("{section}.{key}"), lookup)?;
        }
    }
    Ok(())
}

mod tests;
