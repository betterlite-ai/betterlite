use betterlite_config::sections::openai_credentials::Settings as OpenAiCredentialsSettings;
use betterlite_context::resource_config_selection::vector_stores::VectorStoreFilesConfigTag;
use betterlite_openai::credentials::LiteLlmGlobals;
use secrecy::{ExposeSecret as _, SecretString};

use super::VectorStoreFilesConfigs;
use crate::api::vector_file_http_create_list::config::OpenAiFilesConfig;
use crate::api::vector_file_http_read::config::{OpenAiReadConfig, ReadConfig};
use crate::api::vector_file_http_write::config::OpenAiFileWriteConfig;
use crate::api::vector_search_execution::openai::globals;

// B010's configs for the tags this build serves over the credentials, the module globals and the env key; every other provider has none yet
pub struct FileConfigs {
    pub credentials: OpenAiCredentialsSettings,
    pub globals: LiteLlmGlobals,
    pub env_api_key: Option<SecretString>,
}

impl FileConfigs {
    // Scope the selected key to provider preparation so it never enters SDK logging kwargs.
    #[must_use]
    pub fn with_key(&self, key: Option<SecretString>) -> Self {
        let mut settings = globals(&self.globals);
        settings.api_key = key
            .filter(|value| !value.expose_secret().is_empty())
            .or(settings.api_key);
        Self {
            credentials: self.credentials.clone(),
            globals: settings,
            env_api_key: self.env_api_key.clone(),
        }
    }

    #[must_use]
    pub fn files_config(&self) -> OpenAiFilesConfig<'_> {
        OpenAiFilesConfig::new(
            &self.credentials,
            globals(&self.globals),
            self.env_api_key.clone(),
            self.globals.api_base.clone(),
        )
    }

    #[must_use]
    pub fn write_config(&self) -> OpenAiFileWriteConfig<'_> {
        OpenAiFileWriteConfig {
            settings: &self.credentials,
            globals: globals(&self.globals),
            env_api_key: self.env_api_key.clone(),
            litellm_api_base: self.globals.api_base.clone(),
        }
    }
}

impl VectorStoreFilesConfigs for FileConfigs {
    fn read_config(&self, tag: VectorStoreFilesConfigTag) -> Option<Box<dyn ReadConfig + '_>> {
        match tag {
            VectorStoreFilesConfigTag::OpenAI => Some(Box::new(OpenAiReadConfig::new(
                &self.credentials,
                globals(&self.globals),
                self.env_api_key.clone(),
                self.globals.api_base.clone(),
            ))),
        }
    }
}
